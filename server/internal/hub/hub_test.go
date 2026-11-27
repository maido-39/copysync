package hub_test

import (
	"context"
	"fmt"
	"io"
	"log/slog"
	"sort"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/syaro/copysync/internal/config"
	"github.com/syaro/copysync/internal/hub"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// fakeStore is an in-memory hub.Store. It mirrors the bbolt store's queue
// semantics (monotonic keys, peek without removal, ack by key).
type fakeStore struct {
	mu       sync.Mutex
	devices  map[model.DeviceID]model.Device
	queues   map[model.DeviceID][]model.QueuedItem
	nextKey  map[model.DeviceID]uint64
	settings config.RuntimeSettings
	acls     map[model.BlobID][]model.DeviceID
	lastSeen map[model.DeviceID]time.Time
}

func newFakeStore() *fakeStore {
	return &fakeStore{
		devices:  map[model.DeviceID]model.Device{},
		queues:   map[model.DeviceID][]model.QueuedItem{},
		nextKey:  map[model.DeviceID]uint64{},
		settings: config.DefaultRuntimeSettings(),
		acls:     map[model.BlobID][]model.DeviceID{},
		lastSeen: map[model.DeviceID]time.Time{},
	}
}

func (f *fakeStore) ListDevices() ([]model.Device, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]model.Device, 0, len(f.devices))
	for _, d := range f.devices {
		out = append(out, d)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].ID < out[j].ID })
	return out, nil
}

func (f *fakeStore) GetDevice(id model.DeviceID) (model.Device, bool, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	d, ok := f.devices[id]
	return d, ok, nil
}

func (f *fakeStore) PutDevice(d model.Device) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.devices[d.ID] = d
	return nil
}

func (f *fakeStore) UpdateLastSeen(id model.DeviceID, t time.Time) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.lastSeen[id] = t
	return nil
}

func (f *fakeStore) Enqueue(id model.DeviceID, item model.QueueItem, maxDepth int) (int, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.nextKey[id]++
	f.queues[id] = append(f.queues[id], model.QueuedItem{Key: f.nextKey[id], Item: item})
	trimmed := 0
	for len(f.queues[id]) > maxDepth {
		f.queues[id] = f.queues[id][1:]
		trimmed++
	}
	return trimmed, nil
}

func (f *fakeStore) PeekQueue(id model.DeviceID, after uint64, limit int) ([]model.QueuedItem, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []model.QueuedItem
	for _, it := range f.queues[id] {
		if it.Key > after {
			out = append(out, it)
			if limit > 0 && len(out) >= limit {
				break
			}
		}
	}
	return out, nil
}

func (f *fakeStore) AckQueueItems(id model.DeviceID, keys []uint64) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	drop := map[uint64]bool{}
	for _, k := range keys {
		drop[k] = true
	}
	kept := f.queues[id][:0]
	for _, it := range f.queues[id] {
		if !drop[it.Key] {
			kept = append(kept, it)
		}
	}
	f.queues[id] = kept
	return nil
}

func (f *fakeStore) acl(id model.BlobID) []model.DeviceID {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]model.DeviceID(nil), f.acls[id]...)
}

func (f *fakeStore) queueLen(id model.DeviceID) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.queues[id])
}

func (f *fakeStore) GetSettings() (config.RuntimeSettings, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.settings, nil
}

func (f *fakeStore) RecordActivity(time.Time, int64) error { return nil }

func (f *fakeStore) SetBlobACL(id model.BlobID, _ model.DeviceID, allowed []model.DeviceID) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.acls[id] = append([]model.DeviceID(nil), allowed...)
	return nil
}

// ---------------------------------------------------------------- harness

type harness struct {
	t     *testing.T
	st    *fakeStore
	h     *hub.Hub
	clock atomic.Int64 // unix nanos; read by hub goroutines, advanced by tests
}

func (hs *harness) advance(d time.Duration) { hs.clock.Add(int64(d)) }

func newHarness(t *testing.T) *harness {
	t.Helper()
	st := newFakeStore()
	hs := &harness{t: t, st: st}
	hs.clock.Store(time.Date(2026, 9, 11, 12, 0, 0, 0, time.UTC).UnixNano())
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	hs.h = hub.New(st, log, func() time.Time { return time.Unix(0, hs.clock.Load()).UTC() }, "srv", "Test")
	ctx, cancel := context.WithCancel(context.Background())
	t.Cleanup(cancel)
	go hs.h.Run(ctx)
	return hs
}

func (hs *harness) device(id, pool string) model.Device {
	d := model.Device{ID: model.DeviceID(id), Name: id, Pool: pool}
	_ = hs.st.PutDevice(d)
	return d
}

// connect registers a client with a send buffer of n and consumes its HelloOK.
func (hs *harness) connect(d model.Device, n int) *hub.Client {
	hs.t.Helper()
	c := hub.NewClient(d, n)
	hs.h.Register(c)
	env := hs.recv(c, protocol.TypeHelloOK)
	if env.T != protocol.TypeHelloOK {
		hs.t.Fatalf("first frame for %s = %s, want hello_ok", d.ID, env.T)
	}
	return c
}

// recv pops frames off c.Send (running their Sent hook, like the write pump)
// until one of type typ arrives. Fails after 2s.
func (hs *harness) recv(c *hub.Client, typ string) protocol.Envelope {
	hs.t.Helper()
	deadline := time.After(2 * time.Second)
	for {
		select {
		case f := <-c.Send:
			if f.Sent != nil {
				f.Sent()
			}
			env, err := protocol.DecodeEnvelope(f.B)
			if err != nil {
				hs.t.Fatalf("undecodable frame: %v", err)
			}
			if env.T == typ {
				return env
			}
		case <-deadline:
			hs.t.Fatalf("no %s frame for %s within 2s", typ, c.Device.ID)
		}
	}
}

// recvPresence waits for a presence frame about id with the given online flag
// (earlier presence frames — e.g. the peer's own "online" on connect — are
// skipped) and returns it.
func (hs *harness) recvPresence(c *hub.Client, id model.DeviceID, online bool) protocol.Presence {
	hs.t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		env := hs.recv(c, protocol.TypePresence)
		var p protocol.Presence
		if env.Decode(&p) == nil && p.Device.ID == id && p.Online == online {
			return p
		}
	}
	hs.t.Fatalf("no presence(%s online=%v) for %s within 2s", id, online, c.Device.ID)
	return protocol.Presence{}
}

// expectNone asserts no frame of type typ arrives for 150ms.
func (hs *harness) expectNone(c *hub.Client, typ string) {
	hs.t.Helper()
	timer := time.After(150 * time.Millisecond)
	for {
		select {
		case f := <-c.Send:
			env, _ := protocol.DecodeEnvelope(f.B)
			if env.T == typ {
				hs.t.Fatalf("%s unexpectedly received a %s frame", c.Device.ID, typ)
			}
		case <-timer:
			return
		}
	}
}

func textClip(id string, origin model.DeviceID, text string, targets model.Targets) model.ClipEvent {
	return model.ClipEvent{
		ID: id, OriginDevice: origin, Seq: 1, Mime: []string{"text/plain"},
		InlineText: text, Sha256: "h-" + id, Size: int64(len(text)), Targets: targets,
	}
}

func decodeClip(t *testing.T, env protocol.Envelope) model.ClipEvent {
	t.Helper()
	var ev model.ClipEvent
	if err := env.Decode(&ev); err != nil {
		t.Fatal(err)
	}
	return ev
}

// ---------------------------------------------------------------- tests

func TestAllRoutesWithinOriginPoolOnly(t *testing.T) {
	hs := newHarness(t)
	a, b, c := hs.device("A", ""), hs.device("B", "default"), hs.device("C", "work")
	ca, cb, cc := hs.connect(a, 8), hs.connect(b, 8), hs.connect(c, 8)
	// B and C saw A's presence etc.; drain nothing specific.

	res := hs.h.Route(textClip("t1", a.ID, "hello", model.Targets{All: true}))
	if res.Status != protocol.AckRelayed {
		t.Fatalf("status = %s, want relayed", res.Status)
	}
	if got := decodeClip(t, hs.recv(cb, protocol.TypeClip)); got.InlineText != "hello" {
		t.Fatalf("B got %q", got.InlineText)
	}
	hs.expectNone(cc, protocol.TypeClip) // other pool
	hs.expectNone(ca, protocol.TypeClip) // never echoed to origin
}

func TestExplicitTargetsAndOfflineQueue(t *testing.T) {
	hs := newHarness(t)
	a, b, c := hs.device("A", ""), hs.device("B", ""), hs.device("C", "")
	ca := hs.connect(a, 8)
	cc := hs.connect(c, 8)
	_ = ca

	// B is offline: targeted clip is queued for B only.
	res := hs.h.Route(textClip("t1", a.ID, "for-b", model.Targets{Devices: []model.DeviceID{b.ID}}))
	if res.Status != protocol.AckQueued || len(res.QueuedFor) != 1 || res.QueuedFor[0] != b.ID {
		t.Fatalf("res = %+v, want queued for B", res)
	}
	hs.expectNone(cc, protocol.TypeClip)
	// Enqueue is applied by the hub's write worker, off the Run goroutine.
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 1 }, "clip persisted for B")

	// B connects: hello_ok, then the queued clip; the write pump's Sent hook
	// acknowledges it, so the store is empty afterwards.
	cb := hs.connect(b, 8)
	if got := decodeClip(t, hs.recv(cb, protocol.TypeClip)); got.InlineText != "for-b" {
		t.Fatalf("B drained %q", got.InlineText)
	}
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 0 }, "queue acked after delivery")
}

// Offline backlog thresholds: items older than the TTL are dropped AT DELIVERY
// (not only by the periodic purge), the depth cap keeps only the newest, and
// replayed items carry queued=true so receivers do not notify for each.
func TestQueueBacklogThresholds(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	to := model.Targets{Devices: []model.DeviceID{b.ID}}
	hs.h.Route(textClip("old", a.ID, "stale", to))
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 1 }, "stale clip persisted")
	hs.advance(2 * time.Hour) // past the 1 h default TTL
	for i := 0; i < 25; i++ { // more than the default depth of 20
		hs.h.Route(textClip(fmt.Sprintf("n%d", i), a.ID, fmt.Sprintf("fresh-%d", i), to))
	}
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 20 }, "depth cap keeps the newest 20")
	cb := hs.connect(b, 64)
	first := decodeClip(t, hs.recv(cb, protocol.TypeClip))
	if first.InlineText != "fresh-5" || !first.Queued {
		t.Fatalf("first delivered = %q queued=%v, want fresh-5 (oldest surviving) queued=true", first.InlineText, first.Queued)
	}
	for i := 6; i < 25; i++ {
		if got := decodeClip(t, hs.recv(cb, protocol.TypeClip)); got.InlineText != fmt.Sprintf("fresh-%d", i) {
			t.Fatalf("delivered %q, want fresh-%d", got.InlineText, i)
		}
	}
	hs.expectNone(cb, protocol.TypeClip)
	// Live clips are never marked queued, even if a client sets the flag.
	forged := textClip("live", a.ID, "live", to)
	forged.Queued = true
	hs.h.Route(forged)
	if got := decodeClip(t, hs.recv(cb, protocol.TypeClip)); got.Queued {
		t.Fatal("live clip marked queued")
	}
}

// A stored queue older than the TTL is dropped at delivery even before the
// housekeeping purge runs.
func TestQueueTTLAtDelivery(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	hs.h.Route(textClip("x", a.ID, "expired", model.Targets{Devices: []model.DeviceID{b.ID}}))
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 1 }, "clip persisted")
	hs.advance(61 * time.Minute)
	cb := hs.connect(b, 8)
	hs.expectNone(cb, protocol.TypeClip)
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 0 }, "expired item acked away")
}

func TestQueueLargerThanInitialBatchIsFullyFed(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	hs.st.mu.Lock()
	hs.st.settings.QueueDepthPerDevice = 200 // this test is about paging, not the backlog cap
	hs.st.mu.Unlock()
	hs.h.RefreshSettings()
	const n = 130 // > registerBatch(48) and > a 64-slot send buffer: exercises feedQueue paging
	for i := 0; i < n; i++ {
		hs.h.Route(textClip(fmt.Sprintf("q%03d", i), a.ID, fmt.Sprintf("m%d", i), model.Targets{All: true}))
	}
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == n }, "all clips persisted for B")
	cb := hs.connect(b, 64)
	for i := 0; i < n; i++ {
		got := decodeClip(t, hs.recv(cb, protocol.TypeClip))
		if want := fmt.Sprintf("m%d", i); got.InlineText != want {
			t.Fatalf("item %d = %q, want %q (order must be FIFO across batches)", i, got.InlineText, want)
		}
	}
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 0 }, "all items acked")
}

func TestUnackedItemsSurviveForNextConnection(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	hs.h.Route(textClip("t1", a.ID, "x", model.Targets{All: true}))
	hs.h.Route(textClip("t2", a.ID, "y", model.Targets{All: true}))
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 2 }, "both clips persisted")

	// B connects but its write pump "dies" before writing anything: nothing is
	// acked, so both items must still be in the store for the next connection.
	cb := hub.NewClient(b, 8)
	hs.h.Register(cb)
	hs.h.Unregister(cb)
	if n := hs.st.queueLen(b.ID); n != 2 {
		t.Fatalf("queue after dead connection = %d, want 2 (nothing was written)", n)
	}
	cb2 := hs.connect(b, 8)
	if got := decodeClip(t, hs.recv(cb2, protocol.TypeClip)); got.InlineText != "x" {
		t.Fatalf("redelivered %q first, want x", got.InlineText)
	}
}

func TestReplaceConnectionClosesOld(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	old := hs.connect(b, 8)
	fresh := hs.connect(b, 8)
	select {
	case <-old.Done():
		if !old.Evicted() || old.CloseReason() == "" {
			t.Fatalf("old connection should be an intentional replacement; evicted=%v reason=%q", old.Evicted(), old.CloseReason())
		}
	case <-time.After(time.Second):
		t.Fatal("old connection was not closed on replacement")
	}
	// A stale Unregister for the OLD connection must not remove the new one.
	hs.h.Unregister(old)
	hs.h.Route(textClip("t1", a.ID, "after-replace", model.Targets{All: true}))
	if got := decodeClip(t, hs.recv(fresh, protocol.TypeClip)); got.InlineText != "after-replace" {
		t.Fatalf("new connection got %q", got.InlineText)
	}
}

func TestSlowClientIsEvictedAndAnnouncedOffline(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	ca := hs.connect(a, 16)
	cb := hs.connect(b, 1) // tiny buffer: the first clip fills it, the second cannot be enqueued
	hs.h.Route(textClip("t1", a.ID, "one", model.Targets{All: true}))
	res := hs.h.Route(textClip("t2", a.ID, "two", model.Targets{All: true}))
	if res.Status != protocol.AckQueued {
		t.Fatalf("second clip status = %s, want queued (B evicted)", res.Status)
	}
	select {
	case <-cb.Done():
	case <-time.After(time.Second):
		t.Fatal("slow client was not evicted")
	}
	// The queue holds the clip B could not take, and A learns B is offline.
	waitFor(t, func() bool { return hs.st.queueLen(b.ID) == 1 }, "undelivered clip persisted for B")
	hs.recvPresence(ca, b.ID, false)
}

func TestRejectsMalformedBlobIDAndPlaintextUnderE2E(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	hs.connect(a, 8)
	cb := hs.connect(b, 8)

	ev := textClip("t1", a.ID, "", model.Targets{All: true})
	ev.BlobID = "sha256:./../tls/key.pem"
	if res := hs.h.Route(ev); res.Status != protocol.AckRejected || res.Message != hub.RejectBadBlobID {
		t.Fatalf("malformed blob id: %+v", res)
	}
	hs.expectNone(cb, protocol.TypeClip)

	hs.st.mu.Lock()
	hs.st.settings.E2EEnabled = true
	hs.st.mu.Unlock()
	hs.h.RefreshSettings()
	if res := hs.h.Route(textClip("t2", a.ID, "plain", model.Targets{All: true})); res.Status != protocol.AckRejected || res.Message != hub.RejectE2ERequired {
		t.Fatalf("plaintext under E2E: %+v", res)
	}
	hs.expectNone(cb, protocol.TypeClip)
	enc := textClip("t3", a.ID, "Y2lwaGVy", model.Targets{All: true})
	enc.Enc = &model.EncMeta{Alg: "aes-256-gcm", KeyID: "k"}
	if res := hs.h.Route(enc); res.Status != protocol.AckRelayed {
		t.Fatalf("ciphertext under E2E: %+v", res)
	}
	hs.recv(cb, protocol.TypeClip)
}

func TestBlobACLFollowsRouting(t *testing.T) {
	hs := newHarness(t)
	a, b, c := hs.device("A", ""), hs.device("B", ""), hs.device("C", "")
	hs.connect(a, 8)
	hs.connect(b, 8)
	hs.connect(c, 8)
	const id = model.BlobID("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
	ev := model.ClipEvent{ID: "f1", OriginDevice: a.ID, Mime: []string{"image/png"}, BlobID: id, Name: "x.png",
		OnDemand: true, Size: 10, Sha256: "h", Targets: model.Targets{Devices: []model.DeviceID{b.ID}}}
	if res := hs.h.Route(ev); res.Status != protocol.AckRelayed {
		t.Fatalf("route: %+v", res)
	}
	if !hs.h.AuthorizedForBlob(id, b.ID, hub.BlobFetch) {
		t.Fatal("B (a target) must be allowed to fetch")
	}
	if hs.h.AuthorizedForBlob(id, c.ID, hub.BlobFetch) {
		t.Fatal("C (not a target) must not fetch")
	}
	if !hs.h.AuthorizedForBlob(id, a.ID, hub.BlobSupply) || hs.h.AuthorizedForBlob(id, b.ID, hub.BlobSupply) {
		t.Fatal("only the on-demand origin may supply the blob")
	}
	// Persisted by the write worker, off the Run goroutine.
	waitFor(t, func() bool { return len(hs.st.acl(id)) == 2 }, "ACL (origin+target) persisted")
	// A forged clip from C referencing A's blob must not take over the ACL
	// while A is online.
	forged := ev
	forged.ID, forged.OriginDevice, forged.Targets = "f2", c.ID, model.Targets{All: true}
	hs.h.Route(forged)
	if hs.h.AuthorizedForBlob(id, c.ID, hub.BlobSupply) {
		t.Fatal("forged clip must not become the on-demand supplier")
	}
	// ...and must not widen the fetch ACL to the forger's targets either.
	d := hs.device("D", "")
	hs.connect(d, 8)
	forged.ID, forged.Targets = "f3", model.Targets{Devices: []model.DeviceID{d.ID}}
	hs.h.Route(forged)
	if hs.h.AuthorizedForBlob(id, d.ID, hub.BlobFetch) {
		t.Fatal("forged clip widened the ACL without possession proof")
	}
	// S-M3: once C has PUT the (hash-verified) bytes itself, a clip from C
	// referencing the same id widens the ACL to C's targets — the holder keeps
	// its claim.
	hs.h.NoteBlobSupplied(id, c.ID)
	forged.ID = "f4"
	hs.h.Route(forged)
	if !hs.h.AuthorizedForBlob(id, d.ID, hub.BlobFetch) || !hs.h.AuthorizedForBlob(id, c.ID, hub.BlobFetch) {
		t.Fatal("supplier's clip must widen the ACL to its targets")
	}
	if !hs.h.AuthorizedForBlob(id, a.ID, hub.BlobSupply) || hs.h.AuthorizedForBlob(id, c.ID, hub.BlobSupply) {
		t.Fatal("union must not transfer the on-demand claim")
	}
	waitFor(t, func() bool { return len(hs.st.acl(id)) == 4 }, "merged ACL persisted")
}

// Sending the same blob again to other targets adds recipients (it used to
// replace them, so a still-queued earlier recipient got 404), and a holder that
// reconnected is re-adopted from the persisted origin for on-demand pulls.
func TestBlobACLUnionAndOnDemandAfterReconnect(t *testing.T) {
	hs := newHarness(t)
	a, b, c := hs.device("A", ""), hs.device("B", ""), hs.device("C", "")
	ca := hs.connect(a, 8)
	const id = model.BlobID("sha256:abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd")
	send := func(clip string, to model.DeviceID) {
		hs.h.Route(model.ClipEvent{ID: clip, OriginDevice: a.ID, Mime: []string{"application/pdf"}, BlobID: id, Name: "r.pdf",
			OnDemand: true, Size: 10, Sha256: "h", Targets: model.Targets{Devices: []model.DeviceID{to}}})
	}
	send("c1", b.ID)
	send("c2", c.ID)
	if !hs.h.AuthorizedForBlob(id, b.ID, hub.BlobFetch) || !hs.h.AuthorizedForBlob(id, c.ID, hub.BlobFetch) {
		t.Fatal("both recipients must stay authorized")
	}
	// A reconnects: its live on-demand entry is pruned on unregister.
	hs.h.Unregister(ca)
	if hs.h.RequestBlob(id) {
		t.Fatal("no live holder expected right after unregister")
	}
	ca2 := hs.connect(a, 8)
	if !hs.h.RequestBlobFrom(id, a.ID) {
		t.Fatal("persisted origin back online must be asked for the blob")
	}
	if env := hs.recv(ca2, protocol.TypeBlobReq); env.T != protocol.TypeBlobReq {
		t.Fatalf("holder got %s, want blob_request", env.T)
	}
}

func TestSetPoolValidationAndRoster(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	ca := hs.connect(a, 8)
	hs.connect(b, 8)
	hs.h.SetPool(b.ID, "work")
	// B's connect-time presence (pool "") precedes the set_pool one.
	deadline := time.Now().Add(2 * time.Second)
	for {
		p := hs.recvPresence(ca, b.ID, true)
		if p.Device.Pool == "work" {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("no presence with pool=work after set_pool")
		}
	}
	// The pool is persisted by the async write worker: wait for it.
	waitFor(t, func() bool { d, _, _ := hs.st.GetDevice(b.ID); return d.Pool == "work" }, "pool=work persisted")
	// Over-long / control-character names are ignored.
	hs.h.SetPool(b.ID, "bad\x00name")
	_ = hs.h.Snapshot() // Run-goroutine round trip: the set_pool above has been handled
	hs.h.FlushWrites()
	if d, _, _ := hs.st.GetDevice(b.ID); d.Pool != "work" {
		t.Fatalf("pool after invalid set_pool = %q, want work", d.Pool)
	}
	// Roster reflects online flags and pools.
	snap := hs.h.Snapshot()
	if len(snap) != 2 || !snap[0].Online || !snap[1].Online {
		t.Fatalf("snapshot = %+v", snap)
	}
}

func TestEvictAnnouncesOffline(t *testing.T) {
	hs := newHarness(t)
	a, b := hs.device("A", ""), hs.device("B", "")
	ca := hs.connect(a, 8)
	cb := hs.connect(b, 8)
	hs.h.Evict(b.ID)
	select {
	case <-cb.Done():
	case <-time.After(time.Second):
		t.Fatal("evicted client not closed")
	}
	hs.recvPresence(ca, b.ID, false)
}

func waitFor(t *testing.T, cond func() bool, what string) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for: %s", what)
		}
		time.Sleep(5 * time.Millisecond)
	}
}
