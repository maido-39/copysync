package hub

import (
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// Blob-channel authorization: who may fetch a blob (origin ∪ the referencing
// clip's targets) and who may supply an on-demand one (its origin holder).

// blobACL records who may fetch a blob: the origin holder (the only device
// allowed to PUT it on demand) and the set of devices the referencing clip was
// routed to (origin ∪ targets).
type blobACL struct {
	origin  model.DeviceID
	allowed map[model.DeviceID]bool
}

type blobSuppliedMsg struct {
	id  model.BlobID
	dev model.DeviceID
}

// NoteBlobSupplied records that dev has PUT the full, hash-verified bytes of
// id (called by the HTTP blob handler after a successful store.Put). Blocks
// only for the Run goroutine's turn.
func (h *Hub) NoteBlobSupplied(id model.BlobID, dev model.DeviceID) {
	h.supplied <- blobSuppliedMsg{id: id, dev: dev}
}

// maxSuppliers bounds the per-blob possession set (a device cannot inflate it
// beyond the devices that really uploaded the bytes, but keep it finite).
const maxSuppliers = 64

func (h *Hub) noteSupplied(id model.BlobID, dev model.DeviceID) {
	set := h.blobSupplied[id]
	if set == nil {
		set = make(map[model.DeviceID]bool, 2)
		h.blobSupplied[id] = set
	}
	if len(set) < maxSuppliers {
		set[dev] = true
	}
}

// hasSupplied reports whether dev proved possession of id by uploading it.
func (h *Hub) hasSupplied(id model.BlobID, dev model.DeviceID) bool {
	return h.blobSupplied[id][dev]
}

// BlobAuthMode selects which authorization a blob-channel request needs.
type BlobAuthMode int

const (
	// BlobFetch authorizes a GET: dev must be a recorded recipient of the clip
	// that referenced the blob (origin ∪ targets), or — when no ACL is on record —
	// share the origin's pool.
	BlobFetch BlobAuthMode = iota
	// BlobSupply authorizes an on-demand PUT: dev must be the recorded origin
	// holder of the blob.
	BlobSupply
)

// AuthorizedForBlob reports whether dev is permitted to perform the given
// blob-channel operation on id. It is dispatched onto the Run goroutine so it
// reads the onDemand/blobACL maps without locking.
func (h *Hub) AuthorizedForBlob(id model.BlobID, dev model.DeviceID, mode BlobAuthMode) bool {
	reply := make(chan bool, 1)
	h.blobAuth <- blobAuthReq{id: id, dev: dev, reply: reply, mode: mode}
	return <-reply
}

func (h *Hub) handleBlobAuth(id model.BlobID, dev model.DeviceID, mode BlobAuthMode) bool {
	if mode == BlobSupply {
		// On-demand blobs may only be supplied by the device that advertised them.
		// But EAGER uploads (a small image/file PUT immediately, before/without any
		// on-demand registration) are self-validating: the blob store enforces
		// content-addressing (Put -> ErrHashMismatch unless the bytes hash to the
		// id), so any authenticated device may supply them. Requiring an onDemand
		// entry for every PUT rejected all eager uploads (404) — which broke
		// image/file sync entirely (text is inline and needs no blob).
		if origin, ok := h.onDemand[id]; ok {
			if origin != dev {
				h.dbg("blob_auth-deny", "mode", "supply", "device", dev, "blob", id, "reason", "not the on-demand origin holder", "holder", origin)
			}
			return origin == dev
		}
		return true
	}
	// Fetch path: dev must be in the referencing clip's recipient set.
	if acl, ok := h.blobACL[id]; ok {
		if !acl.allowed[dev] {
			h.dbg("blob_auth-deny", "mode", "fetch", "device", dev, "blob", id, "reason", "not in in-memory ACL")
		}
		return acl.allowed[dev]
	}
	// No ACL recorded for this blob (e.g. it predates this process or was never
	// routed through here). Fall back to pool scoping against the on-demand
	// origin if we know one; otherwise deny. (The HTTP layer additionally falls
	// back to the persisted blob-record ACL when this returns false.)
	origin, ok := h.onDemand[id]
	if !ok {
		h.dbg("blob_auth-deny", "mode", "fetch", "device", dev, "blob", id, "reason", "no in-memory ACL and no on-demand origin")
		return false
	}
	if h.poolOf(origin) != h.poolOf(dev) {
		h.dbg("blob_auth-deny", "mode", "fetch", "device", dev, "blob", id, "reason", "pool mismatch with on-demand origin", "origin", origin)
		return false
	}
	return true
}

// pruneOnDemand drops every on-demand blob holding (and its ACL) owned by id and
// returns how many on-demand entries were removed. It ALSO reclaims blobACL
// entries for EAGER (non-on-demand) blobs originated by id: those never appear in
// h.onDemand, so without this they would accumulate for the whole process
// lifetime (a client-driven memory leak — e.g. a device streaming many distinct
// small images). Once the origin is offline its ACLs are dead weight (a fetch
// would have to come from a still-routed recipient, and the bytes are GC'd on
// TTL), so dropping them caps blobACL at the live origins' distinct blob sets.
func (h *Hub) pruneOnDemand(id model.DeviceID) int {
	pruned := 0
	for blobID, holder := range h.onDemand {
		if holder == id {
			delete(h.onDemand, blobID)
			delete(h.blobACL, blobID)
			pruned++
		}
	}
	// Reclaim any remaining (eager) ACLs whose origin is this now-offline device.
	for blobID, acl := range h.blobACL {
		if acl.origin == id {
			delete(h.blobACL, blobID)
			delete(h.blobSupplied, blobID)
		}
	}
	// And this device's possession records (it re-proves by re-uploading).
	for blobID, set := range h.blobSupplied {
		delete(set, id)
		if len(set) == 0 {
			delete(h.blobSupplied, blobID)
		}
	}
	return pruned
}

func (h *Hub) handleBlobRequest(id model.BlobID) bool {
	origin, ok := h.onDemand[id]
	if !ok {
		h.dbg("blob_request-unknown", "blob", id)
		return false
	}
	c, online := h.clients[origin]
	if !online {
		h.dbg("blob_request-offline", "blob", id, "origin", origin)
		return false
	}
	b, err := protocol.Encode(protocol.TypeBlobReq, protocol.BlobRequest{ID: string(id)})
	if err != nil {
		h.log.Warn("blob_request encode failed", "blob", id, "origin", origin, "err", err)
		return false
	}
	if !c.Enqueue(b) {
		// Origin's send buffer is full: the blob-pull request is silently dropped
		// at the transport. Surface it (previously this returned false with no
		// trace, making on-demand pull failures impossible to diagnose).
		h.dbg("blob_request-drop", "blob", id, "origin", origin, "reason", "origin send buffer full")
		return false
	}
	return true
}
