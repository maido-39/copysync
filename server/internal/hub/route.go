package hub

import (
	"github.com/syaro/copysync/internal/blob"
	"github.com/syaro/copysync/internal/config"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// Clip routing: validation, E2E enforcement, target resolution (pools), live
// relay vs. offline queueing, and the ack disposition.

func (h *Hub) handleRoute(ev model.ClipEvent) RouteResult {
	ev.Queued = false // server-set on queue delivery only; never trust a client's
	// BlobID is client-controlled, gets persisted (SetBlobACL), and is later used
	// by the blob GC as a filesystem path component. Reject anything that is not
	// a well-formed content address before it reaches any of that: a short id
	// would crash-loop housekeeping, a crafted one could delete files outside
	// the blob root (the TLS key → every device must re-pair).
	if ev.BlobID != "" && !blob.ValidID(string(ev.BlobID)) {
		h.log.Warn("rejected clip with malformed blob id", "device", ev.OriginDevice)
		return RouteResult{Status: protocol.AckRejected, Message: RejectBadBlobID}
	}
	// Read settings from the atomic snapshot, not the store: this runs on the hub
	// Run goroutine, so a per-route disk read would serialize every client behind
	// bbolt I/O. The snapshot is refreshed on save (RefreshSettings).
	settings := h.Settings()
	// Enforce E2E on ingest: when E2E is enabled the server must never see, store,
	// echo, or relay plaintext. A clip carrying inline plaintext (text or HTML)
	// with no encryption metadata violates that invariant — reject it before it
	// reaches the monitor feed or any peer. (The broadcast endpoint is the one
	// legitimate plaintext source, and it is already blocked when E2E is on.)
	if settings.E2EEnabled && ev.Enc == nil && (ev.InlineText != "" || ev.Html != "" || ev.BlobID != "") {
		// A blob-bearing clip with no encryption metadata means its referenced
		// payload is plaintext; under enforced E2E it must not be relayed/queued
		// or recorded as an on-demand holder (which would let peers pull the
		// plaintext bytes). Reject before any of that happens.
		h.log.Warn("rejected plaintext clip while E2E enforced", "device", ev.OriginDevice)
		return RouteResult{Status: protocol.AckRejected, Message: RejectE2ERequired}
	}
	// An on-demand blob that could never be supplied: the origin's eventual PUT
	// would get 413, after every recipient's GET had long-polled for 60s and
	// 504'd. Refuse up front so the sender learns immediately.
	if ev.OnDemand && ev.BlobID != "" && settings.BlobMaxBytes > 0 && ev.Size > settings.BlobMaxBytes {
		h.log.Warn("rejected on-demand clip over blob cap", "device", ev.OriginDevice, "size", ev.Size, "cap", settings.BlobMaxBytes)
		return RouteResult{Status: protocol.AckRejected, Message: RejectTooLarge}
	}
	h.publishMonitor(ev, settings.E2EEnabled)
	{
		now, size := h.now(), ev.Size
		h.async(func() { _ = h.store.RecordActivity(now, size) })
	}
	targets := h.resolveTargets(ev)
	// Authorize the blob channel against this clip: record the recipient set
	// (origin ∪ targets) so a later GET /blob/<id> is only served to a device the
	// clip was actually routed to (mirroring resolveTargets' pool/target scoping).
	if ev.BlobID != "" {
		// Refuse to let one device clobber a blob already claimed by a DIFFERENT,
		// still-connected origin: BlobID/OnDemand are client-controlled, so an
		// attacker could otherwise forge a clip referencing a victim's blob id to
		// take over its ACL (denying the real recipients) and its on-demand origin
		// (redirecting/withholding pulls). The legitimate holder keeps its claim
		// until it disconnects (pruneOnDemand) or re-registers the blob itself. The
		// clip itself is still relayed to its targets below; only the blob-supplier
		// bookkeeping is protected. claimOK gates both the ACL and on-demand writes.
		claimOK := true
		if cur, exists := h.blobACL[ev.BlobID]; exists && cur.origin != ev.OriginDevice {
			if _, online := h.clients[cur.origin]; online {
				claimOK = false
				if h.hasSupplied(ev.BlobID, ev.OriginDevice) {
					// S-M3: the sender has uploaded these exact bytes itself (the
					// store verified the hash), so it could share them anyway —
					// widen the existing ACL to its targets without touching the
					// holder's claim. Without that proof the clip is relayed but
					// the blob stays unreachable to the new targets (404), which is
					// the forgery defence.
					merged := make([]model.DeviceID, 0, len(cur.allowed)+len(targets)+1)
					for d := range cur.allowed {
						merged = append(merged, d)
					}
					add := func(d model.DeviceID) {
						if !cur.allowed[d] {
							cur.allowed[d] = true
							merged = append(merged, d)
						}
					}
					add(ev.OriginDevice)
					for _, d := range targets {
						add(d.ID)
					}
					h.dbg("blob-acl-union", "blob", ev.BlobID, "holder", cur.origin, "supplier", ev.OriginDevice, "allowed", len(merged))
					id, origin := ev.BlobID, cur.origin
					h.async(func() {
						if err := h.store.SetBlobACL(id, origin, merged); err != nil {
							h.log.Warn("persist blob ACL (union) failed", "blob", id, "err", err)
						}
					})
				} else {
					h.dbg("blob-claim-rejected", "blob", ev.BlobID, "holder", cur.origin, "attempted_by", ev.OriginDevice)
				}
			}
		}
		if claimOK {
			allowed := make(map[model.DeviceID]bool, len(targets)+1)
			allowedList := make([]model.DeviceID, 0, len(targets)+1)
			addAllowed := func(id model.DeviceID) {
				if !allowed[id] {
					allowed[id] = true
					allowedList = append(allowedList, id)
				}
			}
			// Re-referencing a blob (same file sent again to other targets) must
			// ADD recipients: replacing the set made an earlier, still-queued
			// recipient's GET 404.
			if cur, exists := h.blobACL[ev.BlobID]; exists {
				for d := range cur.allowed {
					addAllowed(d)
				}
			}
			addAllowed(ev.OriginDevice)
			for _, d := range targets {
				addAllowed(d.ID)
			}
			h.blobACL[ev.BlobID] = blobACL{origin: ev.OriginDevice, allowed: allowed}
			// Persist the ACL alongside the blob record so a GET stays authorizable
			// after the origin disconnects (its in-memory ACL is pruned on unregister).
			// One bbolt write per blob-clip; blob clips are infrequent. The persisted
			// copy is reclaimed with the record when the blob is GC'd (DeleteBlobEntry).
			{
				id, origin := ev.BlobID, ev.OriginDevice
				h.async(func() {
					if err := h.store.SetBlobACL(id, origin, allowedList); err != nil {
						h.log.Warn("persist blob ACL failed", "blob", id, "err", err)
					}
				})
			}
			// Remember who holds an on-demand blob so a later GET can pull it from them.
			if ev.OnDemand {
				h.onDemand[ev.BlobID] = ev.OriginDevice
			}
		}
	}
	var queuedFor []model.DeviceID
	relayedAny := false

	for _, dev := range targets {
		if dev.ID == ev.OriginDevice {
			continue // never echo back to the origin
		}
		if c, ok := h.clients[dev.ID]; ok {
			b, err := protocol.Encode(protocol.TypeClip, ev)
			if err != nil {
				continue
			}
			if c.Enqueue(b) {
				relayedAny = true
				continue
			}
			// Slow client: disconnect and queue; it reconnects and drains. Reclaim
			// its on-demand blob holdings here too — handleUnregister will see the
			// registry entry already gone (stale branch) and skip pruning otherwise.
			h.dbg("evict", "device", dev.ID, "reason", "send buffer full", "side", "server")
			c.Close("send buffer full")
			delete(h.clients, dev.ID)
			h.pruneOnDemand(dev.ID)
			// The transport's later Unregister sees a stale entry and skips the
			// presence broadcast, so announce offline here — otherwise every
			// roster showed this device online until its next reconnect.
			h.touchLastSeen(dev.ID)
			h.broadcastPresence(c.Device, false, "")
		}
		h.enqueue(dev.ID, ev, settings.QueueDepthPerDevice)
		queuedFor = append(queuedFor, dev.ID)
	}

	status := protocol.AckRelayed
	if !relayedAny && len(queuedFor) > 0 {
		status = protocol.AckQueued
	}
	if h.debug {
		recipients := make([]model.DeviceID, 0, len(targets))
		for _, d := range targets {
			recipients = append(recipients, d.ID)
		}
		h.dbg("route", "origin", ev.OriginDevice, "pool", h.poolOf(ev.OriginDevice),
			"blob", ev.BlobID, "on_demand", ev.OnDemand, "recipients", recipients,
			"queued_for", queuedFor, "status", status)
	}
	return RouteResult{Status: status, QueuedFor: queuedFor}
}

func (h *Hub) resolveTargets(ev model.ClipEvent) []model.Device {
	if ev.Targets.Broadcast {
		// Admin server broadcast: reach every device across ALL pools (unlike All,
		// which is pool-scoped via the origin's pool).
		return h.devices()
	}
	if ev.Targets.All {
		// "all" routes to every device in the origin's share pool.
		devs := h.devices()
		pool := h.poolOf(ev.OriginDevice)
		out := make([]model.Device, 0, len(devs))
		for _, d := range devs {
			if poolName(d.Pool) == pool {
				out = append(out, d)
			}
		}
		return out
	}
	out := make([]model.Device, 0, len(ev.Targets.Devices))
	for _, id := range ev.Targets.Devices {
		if d, found := h.device(id); found {
			out = append(out, d)
		}
	}
	return out
}

// poolName normalizes an empty pool to "default".
func poolName(p string) string {
	if p == "" {
		return "default"
	}
	return p
}

func (h *Hub) poolOf(id model.DeviceID) string {
	if d, found := h.device(id); found {
		return poolName(d.Pool)
	}
	return "default"
}

// availablePools is the union of admin-configured pools and any pool a device
// currently belongs to, always including "default".
func (h *Hub) availablePools(settings config.RuntimeSettings) []string {
	seen := map[string]bool{}
	out := []string{}
	add := func(p string) {
		p = poolName(p)
		if !seen[p] {
			seen[p] = true
			out = append(out, p)
		}
	}
	add("default")
	for _, p := range settings.Pools {
		add(p)
	}
	for _, d := range h.devices() {
		add(d.Pool)
	}
	return out
}
