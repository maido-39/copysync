package hub

import (
	"time"

	"github.com/syaro/copysync/internal/config"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// Offline-queue delivery: what a (re)connecting device receives before and
// after it is inserted into the registry, and how delivered items are
// acknowledged back to the store.

type registerReq struct {
	client *Client
	// settings is the caller's cached runtime-settings snapshot, passed in so the
	// hub critical section builds HelloOK without a store hit.
	settings config.RuntimeSettings
	// drained holds the first batch of the device's offline queue, already peeked
	// from the store and pre-encoded by the transport goroutine (outside the
	// critical section). The hub enqueues these into the client's send buffer
	// AHEAD of inserting it into the registry, so queued clips precede any live
	// clip. enqueued reports how many of them fit (the batch is sized to always
	// fit a fresh client, so this is defensive); the rest stay in the store.
	drained  []queuedFrame
	enqueued *int
	reply    chan struct{}
}

// queuedFrame is a pre-encoded offline-queue item. Its Frame.Sent hook
// acknowledges (deletes) the persisted item once the write pump has written it.
type queuedFrame struct {
	key   uint64
	frame Frame
}

// registerBatch is how many queued clips are handed to the hub for the initial
// (ordered, pre-registration) push. It must fit the transport's send buffer (64)
// alongside HelloOK; the remainder is fed after registration by feedQueue.
const registerBatch = 48

// Register adds a client, sends it HelloOK followed by any queued clips, and
// announces its presence. It blocks until registration completes.
//
// Register runs on the per-connection transport goroutine, so all its disk-bound
// work — reading the runtime settings (from the atomic cache) and draining +
// encoding the offline queue — happens HERE, off the single hub Run goroutine.
// Only the tiny critical section (registry insert + roster snapshot + presence
// broadcast, all in-memory) is dispatched to Run via the register channel, so a
// reconnect storm no longer stalls Route/Roster/BlobReq for every other client
// behind another client's DrainQueue. Any queue frames that could not be enqueued
// (send buffer full) are re-persisted here — again off the Run goroutine.
func (h *Hub) Register(c *Client) {
	id := c.Device.ID
	settings := h.Settings()

	// Peek (NOT drain) + pre-encode the first batch outside the critical section.
	// Items stay persisted until the write pump has actually written their frame
	// (Frame.Sent → AckQueueItems). The old drain-first design deleted the bucket
	// before anything was sent, so a write failure on a flaky link lost every
	// item that was in flight.
	h.flushWrites() // an Enqueue still in the write worker must be visible to the peek
	drained := h.peekQueue(id, 0, registerBatch)

	var enqueued int
	reply := make(chan struct{})
	h.register <- registerReq{client: c, settings: settings, drained: drained, enqueued: &enqueued, reply: reply}
	<-reply

	// Everything not pushed by the hub — the tail beyond the first batch, and any
	// clip routed to this device between the peek above and the registry insert
	// (we still looked offline, so it was persisted; it used to sit there until
	// the NEXT reconnect) — is fed after registration, blocking on the send
	// buffer off the hub goroutine.
	var after uint64
	if enqueued > 0 {
		after = drained[enqueued-1].key
	}
	go h.feedQueue(c, after)
}

// peekQueue reads up to limit queued items after key `after`, each wrapped as a
// Frame whose Sent hook acknowledges it once written. Unencodable items are
// acknowledged (dropped) on the spot rather than re-read forever.
func (h *Hub) peekQueue(id model.DeviceID, after uint64, limit int) []queuedFrame {
	items, err := h.store.PeekQueue(id, after, limit)
	if err != nil {
		h.log.Warn("peek queue failed", "device", id, "err", err)
		return nil
	}
	// The age threshold is enforced HERE, at delivery: the housekeeping purge
	// only runs every few minutes, so without this a device reconnecting just
	// after an item expired still got it.
	ttl := time.Duration(h.Settings().QueueItemTTLSeconds) * time.Second
	now := h.now()
	out := make([]queuedFrame, 0, len(items))
	var stale []uint64
	for _, it := range items {
		if ttl > 0 && now.Sub(it.Item.EnqueuedAt) > ttl {
			stale = append(stale, it.Key)
			continue
		}
		ev := it.Item.Event
		ev.Queued = true // a replayed backlog item: receivers apply it quietly
		b, err := protocol.Encode(protocol.TypeClip, ev)
		if err != nil {
			_ = h.store.AckQueueItems(id, []uint64{it.Key})
			continue
		}
		key := it.Key
		out = append(out, queuedFrame{key: key, frame: Frame{B: b, Sent: func() {
			if err := h.store.AckQueueItems(id, []uint64{key}); err != nil {
				h.log.Warn("ack queue item failed", "device", id, "key", key, "err", err)
			}
		}}})
	}
	if len(stale) > 0 {
		_ = h.store.AckQueueItems(id, stale)
		h.log.Info("dropped stale queued clips at delivery", "device", id, "dropped", len(stale), "ttl", ttl)
		if len(out) == 0 && len(items) == limit {
			// A whole page was stale: keep paging (the caller stops on an empty page).
			return h.peekQueue(id, items[len(items)-1].Key, limit)
		}
	}
	return out
}

// feedQueue pushes the rest of a device's offline queue after registration,
// page by page, blocking on the send buffer. It stops when the store has no
// more items past `after` or the client is closed. Bounded so a queue that
// keeps refilling faster than it drains cannot pin this goroutine forever.
func (h *Hub) feedQueue(c *Client, after uint64) {
	id := c.Device.ID
	for page := 0; page < 64; page++ {
		h.flushWrites()
		frames := h.peekQueue(id, after, registerBatch)
		if len(frames) == 0 {
			return
		}
		for _, qf := range frames {
			// Leave half the send buffer for live traffic (clips, acks, presence,
			// blob_request, token_rotate): a backlog replay that kept it full made
			// handleRoute's non-blocking enqueue fail and EVICT a healthy client.
			for len(c.Send) > cap(c.Send)/2 {
				select {
				case <-c.Done():
					return
				case <-time.After(20 * time.Millisecond):
				}
			}
			select {
			case c.Send <- qf.frame:
			case <-c.Done():
				return
			}
		}
		after = frames[len(frames)-1].key
	}
}

// enqueue persists a clip for an offline device — off the Run goroutine, in
// order with every other store write (so FIFO delivery order is preserved).
func (h *Hub) enqueue(id model.DeviceID, ev model.ClipEvent, depth int) {
	item := model.QueueItem{Event: ev, EnqueuedAt: h.now()}
	h.async(func() {
		trimmed, err := h.store.Enqueue(id, item, depth)
		if err != nil {
			h.log.Warn("enqueue failed", "device", id, "err", err)
		} else if trimmed > 0 {
			// Depth cap reached: the oldest queued clips for this device were
			// dropped (previously silent).
			h.log.Warn("offline queue full — oldest clips dropped", "device", id, "dropped", trimmed, "depth", depth)
		}
	})
}
