package hub

import (
	"strings"

	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// Client registry: register / unregister / replace / evict, pool changes,
// roster snapshots and presence broadcasts. Every function here runs on the Run
// goroutine.

// maxPoolNameLen bounds a client-chosen pool name (set_pool).
const maxPoolNameLen = 64

func (h *Hub) handleRegister(r registerReq) {
	c := r.client
	id := c.Device.ID
	settings := r.settings
	if old, ok := h.clients[id]; ok {
		h.dbg("replace", "device", id, "reason", "replaced by a newer connection", "side", "server")
		old.Close("replaced by a newer connection")
		delete(h.clients, id)
	}
	_ = h.store.UpdateLastSeen(id, h.now())

	// Insert into the registry first so the client's own HelloOK roster shows it
	// online (preserving prior behavior). Ordering with any live clip is still safe
	// because this whole handler runs on the single Run goroutine: no concurrent
	// Route can enqueue to this client until handleRegister returns, and HelloOK +
	// the drained queue are enqueued below before that happens.
	h.clients[id] = c
	h.dbg("register", "device", id, "name", c.Device.Name, "pool", poolName(c.Device.Pool), "online_count", len(h.clients))

	// The roster snapshot and availablePools read the clients map, so HelloOK is
	// built here on the Run goroutine; settings come from the caller's cached
	// snapshot (no store hit in the critical section).
	ok := protocol.HelloOK{
		ServerID:          h.serverID,
		ServerName:        h.serverName,
		E2E:               settings.E2EEnabled,
		You:               c.Device,
		Roster:            h.snapshot(),
		MaxMsg:            settings.MaxMessageBytes,
		BlobCap:           settings.BlobMaxBytes,
		OnDemandThreshold: settings.OnDemandThresholdBytes,
		Pools:             h.availablePools(settings),
		Pool:              poolName(c.Device.Pool),
	}
	if b, err := protocol.Encode(protocol.TypeHelloOK, ok); err == nil {
		c.Enqueue(b)
	}

	// Deliver the first batch of the offline queue (oldest first), pre-encoded off
	// the hot path by the transport goroutine. The batch is sized to fit a fresh
	// send buffer; anything that does not (defensive) simply stays persisted and
	// is fed by the caller after registration.
	n := 0
	for _, qf := range r.drained {
		if !c.EnqueueFrame(qf.frame) {
			break
		}
		n++
	}
	if r.enqueued != nil {
		*r.enqueued = n
	}

	h.broadcastPresence(c.Device, true, id)
	close(r.reply)
}

func (h *Hub) handleUnregister(c *Client) {
	id := c.Device.ID
	if cur, ok := h.clients[id]; ok && cur == c {
		delete(h.clients, id)
		_ = h.store.UpdateLastSeen(id, h.now())
		// Prune on-demand blob holdings owned by this device: once it is offline,
		// nobody can pull those blobs from it, so the entries are dead weight.
		// (Previously this map was never cleaned up and grew unbounded.)
		pruned := h.pruneOnDemand(id)
		h.dbg("unregister", "device", id, "reason", c.CloseReason(), "evicted", c.Evicted(), "online_count", len(h.clients), "ondemand_pruned", pruned, "ondemand_size", len(h.onDemand))
		h.broadcastPresence(c.Device, false, "")
	} else {
		// A stale unregister for a connection that was already replaced/evicted;
		// the current registry entry (if any) belongs to a newer connection.
		h.dbg("unregister-stale", "device", id, "reason", c.CloseReason(), "evicted", c.Evicted())
	}
}

func (h *Hub) handleEvict(id model.DeviceID) {
	c, ok := h.clients[id]
	if !ok {
		h.dbg("evict-by-id-absent", "device", id)
		return
	}
	c.Close("device deleted")
	delete(h.clients, id)
	// Drop any on-demand blob holdings owned by this device; nobody can pull them
	// from a connection that is being torn down.
	pruned := h.pruneOnDemand(id)
	h.dbg("evict-by-id", "device", id, "ondemand_pruned", pruned, "online_count", len(h.clients))
	// The store record is already gone, so announce offline using the client's
	// own device snapshot.
	h.broadcastPresence(c.Device, false, "")
}

// SetPool changes a device's share pool and refreshes the roster for everyone.
func (h *Hub) SetPool(id model.DeviceID, pool string) {
	reply := make(chan struct{})
	h.setPool <- setPoolReq{id: id, pool: poolName(pool), reply: reply}
	<-reply
}

func (h *Hub) handleSetPool(id model.DeviceID, pool string) {
	// Client-supplied and broadcast to every device + persisted: bound it. Ad-hoc
	// pool names are a feature (availablePools merges them), so no whitelist —
	// just length and printability.
	if len(pool) > maxPoolNameLen || strings.ContainsFunc(pool, func(r rune) bool { return r < 0x20 || r == 0x7f }) {
		h.log.Warn("rejected set_pool", "device", id, "len", len(pool))
		return
	}
	dev, found, err := h.store.GetDevice(id)
	if err != nil || !found || poolName(dev.Pool) == pool {
		return
	}
	dev.Pool = pool
	if err := h.store.PutDevice(dev); err != nil {
		h.log.Warn("set pool failed", "device", id, "err", err)
		return
	}
	if c, ok := h.clients[id]; ok {
		c.Device.Pool = pool
	}
	h.log.Info("device pool changed", "device", id, "pool", pool)
	h.broadcastPresence(dev, true, "")
}

func (h *Hub) snapshot() []protocol.DeviceInfo {
	devs, _ := h.store.ListDevices()
	out := make([]protocol.DeviceInfo, 0, len(devs))
	for _, d := range devs {
		_, online := h.clients[d.ID]
		out = append(out, protocol.DeviceInfo{Device: d, Online: online})
	}
	return out
}

func (h *Hub) broadcastPresence(d model.Device, online bool, exclude model.DeviceID) {
	b, err := protocol.Encode(protocol.TypePresence, protocol.Presence{Device: d, Online: online})
	if err != nil {
		return
	}
	for id, c := range h.clients {
		if id == exclude {
			continue
		}
		c.Enqueue(b)
	}
}
