// Package hub is the real-time core: it owns the registry of connected clients
// and routes clip events to their targets, queueing for offline devices. All
// access to the client registry happens on a single goroutine (Run); every
// other caller communicates with it through channels, so the map needs no mutex.
package hub

import (
	"context"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	"github.com/syaro/copysync/internal/config"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
)

// Store is the persistence subset the hub needs.
type Store interface {
	ListDevices() ([]model.Device, error)
	GetDevice(model.DeviceID) (model.Device, bool, error)
	PutDevice(model.Device) error
	UpdateLastSeen(model.DeviceID, time.Time) error
	Enqueue(model.DeviceID, model.QueueItem, int) (int, error)
	PeekQueue(id model.DeviceID, after uint64, limit int) ([]model.QueuedItem, error)
	AckQueueItems(id model.DeviceID, keys []uint64) error
	GetSettings() (config.RuntimeSettings, error)
	RecordActivity(time.Time, int64) error
	// SetBlobACL persists a blob's fetch ACL (origin ∪ targets) onto its record so
	// a later GET stays authorizable after the origin disconnects (regression fix:
	// pruneOnDemand drops the in-memory ACL on unregister — the persisted copy is
	// the fallback and is reclaimed with the record on blob GC).
	SetBlobACL(model.BlobID, model.DeviceID, []model.DeviceID) error
}

// Clock returns the current time (overridable in tests).
type Clock func() time.Time

// RouteResult is returned to a sending client so it can build its ack.
type RouteResult struct {
	Status    string
	QueuedFor []model.DeviceID
	// Message is a machine-readable reason for a rejection ("e2e_required",
	// "bad_blob_id"), relayed in the ack so clients can tell the user WHY a copy
	// silently went nowhere.
	Message string
}

// Rejection reasons carried in RouteResult.Message / Ack.Message.
const (
	RejectE2ERequired = "e2e_required"
	RejectBadBlobID   = "bad_blob_id"
	RejectBadClip     = "bad_clip"  // frame did not decode (transport-level)
	RejectTooLarge    = "too_large" // on-demand blob larger than the server's blobMaxBytes
)

type routeReq struct {
	ev    model.ClipEvent
	reply chan RouteResult
}

type setPoolReq struct {
	id    model.DeviceID
	pool  string
	reply chan struct{}
}

type rosterReq struct {
	reply chan []protocol.DeviceInfo
}

type blobReqMsg struct {
	id     model.BlobID
	origin model.DeviceID // fallback holder (persisted) when the live entry is gone
	reply  chan bool
}

type blobAuthReq struct {
	id    model.BlobID
	dev   model.DeviceID
	mode  BlobAuthMode
	reply chan bool
}

// Hub owns the registry of connected clients and routes clips.
type Hub struct {
	store      Store
	log        *slog.Logger
	now        Clock
	serverID   string
	serverName string
	debug      bool // verbose connection-lifecycle logging (COPYSYNC_DEBUG=1)

	register   chan registerReq
	unregister chan *Client
	route      chan routeReq
	roster     chan rosterReq
	blobReq    chan blobReqMsg
	blobAuth   chan blobAuthReq
	supplied   chan blobSuppliedMsg
	setPool    chan setPoolReq
	evict      chan model.DeviceID

	// settings caches the runtime settings behind an atomic snapshot so per-route
	// reads (and the register handshake) never hit the store on the hot path. It is
	// refreshed at startup (LoadSettings) and whenever the admin saves settings
	// (RefreshSettings, called from PutSettings). Holds a *config.RuntimeSettings.
	settings atomic.Pointer[config.RuntimeSettings]

	clients  map[model.DeviceID]*Client      // owned by Run only
	onDemand map[model.BlobID]model.DeviceID // on-demand blobId -> origin holder; owned by Run
	// blobACL authorizes the blob channel: blobId -> the device set permitted to
	// fetch it (origin ∪ the referencing clip's targets), so a paired device can
	// only pull blobs it was actually a recipient of. Owned by Run.
	blobACL map[model.BlobID]blobACL
	// blobSupplied records which devices have PUT a blob's full bytes (the store
	// verifies the hash), i.e. provably possess it. A later clip from such a
	// device referencing the same id widens the ACL to its targets (S-M3) even
	// while another origin holds the claim — a forged clip without the bytes
	// still cannot. Owned by Run; pruned with the ACL / on disconnect.
	blobSupplied map[model.BlobID]map[model.DeviceID]bool

	monMu     sync.Mutex                // guards the live-monitor subscribers + ring
	monSubs   map[int]chan MonitorEvent // admin live-monitor subscribers
	monSeq    int
	monRecent []MonitorEvent // recent events replayed to a new subscriber

	// Store WRITES from the Run goroutine (last-seen, activity, offline-queue
	// enqueue, blob ACL) go through this in-order worker instead of running
	// inline: every one is an fsync'd bbolt transaction, and inline they
	// serialized every connected client behind disk latency — a clip with N
	// offline targets stalled the whole server for N+1 fsyncs, long enough on a
	// NAS-backed data dir for readPump to miss pongs and the watchdog to reap a
	// HEALTHY connection. writesDone is closed once the worker has drained.
	writes     chan func()
	writesDone chan struct{}

	// Device registry cache (Run goroutine only): the list was re-read from bbolt
	// on every route / register / roster. See devices().
	devCache   []model.Device
	devByID    map[model.DeviceID]model.Device
	devCacheAt time.Time
	devDirty   bool
}

// New creates a hub.
func New(store Store, log *slog.Logger, now Clock, serverID, serverName string) *Hub {
	if now == nil {
		now = time.Now
	}
	h := &Hub{
		store:        store,
		log:          log,
		now:          now,
		serverID:     serverID,
		serverName:   serverName,
		register:     make(chan registerReq),
		unregister:   make(chan *Client),
		route:        make(chan routeReq),
		roster:       make(chan rosterReq),
		blobReq:      make(chan blobReqMsg),
		blobAuth:     make(chan blobAuthReq),
		supplied:     make(chan blobSuppliedMsg),
		setPool:      make(chan setPoolReq),
		evict:        make(chan model.DeviceID),
		clients:      make(map[model.DeviceID]*Client),
		onDemand:     make(map[model.BlobID]model.DeviceID),
		blobACL:      make(map[model.BlobID]blobACL),
		blobSupplied: make(map[model.BlobID]map[model.DeviceID]bool),
		monSubs:      make(map[int]chan MonitorEvent),
		writes:       make(chan func(), 4096),
		writesDone:   make(chan struct{}),
		devDirty:     true,
	}
	// Prime the settings snapshot from the store so the very first route/register
	// has a value; on error we fall back to defaults rather than a nil pointer.
	h.RefreshSettings()
	return h
}

// RefreshSettings reloads the runtime-settings snapshot from the store into the
// atomic cache. It is called at startup and after the admin saves settings
// (wired from PutSettings), so per-route reads via Settings() never touch disk.
func (h *Hub) RefreshSettings() {
	s, err := h.store.GetSettings()
	if err != nil && h.log != nil {
		h.log.Warn("refresh settings snapshot failed; keeping previous/defaults", "err", err)
	}
	// GetSettings already returns normalized defaults even on error, so caching the
	// returned value is safe.
	h.settings.Store(&s)
}

// Settings returns the cached runtime-settings snapshot without hitting the store.
// It never returns a zero value: the snapshot is primed in New and refreshed on
// save. Safe to call from any goroutine.
func (h *Hub) Settings() config.RuntimeSettings {
	if p := h.settings.Load(); p != nil {
		return *p
	}
	return config.DefaultRuntimeSettings()
}

// SetDebug toggles verbose connection-lifecycle logging. It is meant to be
// called once at startup (e.g. when COPYSYNC_DEBUG=1) before Run starts, so no
// synchronization is needed. Debug lines are emitted via the hub's logger,
// prefixed with "ws-debug" so they are easy to grep.
func (h *Hub) SetDebug(on bool) { h.debug = on }

// dbg emits a greppable verbose connection-lifecycle line when debug is enabled.
func (h *Hub) dbg(event string, args ...any) {
	if !h.debug {
		return
	}
	h.log.Info("ws-debug "+event, args...)
}

// async schedules a store write on the in-order write worker so the Run
// goroutine never waits on an fsync. If the worker is saturated the caller
// blocks (back-pressure preserves ordering — running the write inline would let
// it overtake earlier ones); once the worker has stopped (shutdown) the write
// runs inline so nothing is lost.
func (h *Hub) async(fn func()) {
	select {
	case h.writes <- fn:
	case <-h.writesDone:
		fn()
	}
}

// FlushWrites is flushWrites for callers outside the package (the blob HTTP
// handler consults the persisted blob ACL as a fallback and must not race the
// async SetBlobACL that is still sitting in the worker).
func (h *Hub) FlushWrites() { h.flushWrites() }

// flushWrites blocks until every write scheduled before it has been applied.
// The offline-queue reader (Register / feedQueue, on the transport goroutine)
// calls this before peeking so an Enqueue still sitting in the worker's buffer
// cannot be missed and left unread until the next reconnect.
func (h *Hub) flushWrites() {
	done := make(chan struct{})
	select {
	case h.writes <- func() { close(done) }:
	case <-h.writesDone:
		return
	}
	// Bounded: under a storage fsync stall the worker's backlog can take tens
	// of seconds, and Register runs BEFORE the connection's read pump starts —
	// an unbounded wait here let the idle watchdog reap a healthy client whose
	// pongs nobody was consuming. Past the bound we proceed with the peek; a
	// still-pending Enqueue is picked up by feedQueue's later flush+peek.
	select {
	case <-done:
	case <-h.writesDone:
	case <-time.After(flushWritesMax):
		h.log.Warn("store write worker backlog exceeded flush bound; proceeding without full flush", "bound", flushWritesMax)
	}
}

// flushWritesMax bounds how long a queue reader waits for the write worker.
const flushWritesMax = 5 * time.Second

// writeLoop is the write worker. On shutdown it drains what is buffered (a
// queued offline clip must survive a restart), then closes writesDone so late
// callers fall back to inline writes, then drains once more for anything that
// slipped in between.
func (h *Hub) writeLoop(ctx context.Context) {
	drain := func() {
		for {
			select {
			case fn := <-h.writes:
				fn()
			default:
				return
			}
		}
	}
	for {
		select {
		case fn := <-h.writes:
			fn()
		case <-ctx.Done():
			drain()
			close(h.writesDone)
			drain()
			return
		}
	}
}

// Run is the hub's event loop; it returns when ctx is cancelled and the write
// worker has drained.
func (h *Hub) Run(ctx context.Context) {
	go h.writeLoop(ctx)
	for {
		select {
		case <-ctx.Done():
			<-h.writesDone
			return
		case r := <-h.register:
			h.handleRegister(r)
		case c := <-h.unregister:
			h.handleUnregister(c)
		case r := <-h.route:
			r.reply <- h.handleRoute(r.ev)
		case r := <-h.roster:
			r.reply <- h.snapshot()
		case r := <-h.blobReq:
			if _, ok := h.onDemand[r.id]; !ok && r.origin != "" {
				// The holder reconnected since it advertised (unregister prunes its
				// on-demand entries, but clients keep their holds): re-adopt it.
				if _, online := h.clients[r.origin]; online {
					h.onDemand[r.id] = r.origin
				}
			}
			r.reply <- h.handleBlobRequest(r.id)
		case m := <-h.supplied:
			h.noteSupplied(m.id, m.dev)
		case r := <-h.blobAuth:
			r.reply <- h.handleBlobAuth(r.id, r.dev, r.mode)
		case r := <-h.setPool:
			h.handleSetPool(r.id, r.pool)
			close(r.reply)
		case id := <-h.evict:
			h.handleEvict(id)
		}
	}
}

// Unregister removes a client and announces that it went offline.
func (h *Hub) Unregister(c *Client) { h.unregister <- c }

// Evict tears down any live connection for id and corrects presence. It is meant
// to be called after the device has been deleted or revoked from the store, so
// an already-open session is cut off immediately rather than continuing to relay
// clips and serve on-demand blobs until it happens to disconnect. No-op if the
// device has no live connection.
func (h *Hub) Evict(id model.DeviceID) { h.evict <- id }

// Route relays a clip to its targets and returns the disposition for an ack.
func (h *Hub) Route(ev model.ClipEvent) RouteResult {
	reply := make(chan RouteResult, 1)
	h.route <- routeReq{ev: ev, reply: reply}
	return <-reply
}

// Snapshot returns the current roster with online flags.
func (h *Hub) Snapshot() []protocol.DeviceInfo {
	reply := make(chan []protocol.DeviceInfo, 1)
	h.roster <- rosterReq{reply: reply}
	return <-reply
}

// RequestBlob asks the origin holder of an on-demand blob to upload it now.
// Returns false if the blob's origin is unknown or currently offline.
func (h *Hub) RequestBlob(id model.BlobID) bool { return h.RequestBlobFrom(id, "") }

// RequestBlobFrom is RequestBlob with a fallback holder (the blob record's
// persisted origin) used when the live on-demand entry was pruned.
func (h *Hub) RequestBlobFrom(id model.BlobID, origin model.DeviceID) bool {
	reply := make(chan bool, 1)
	h.blobReq <- blobReqMsg{id: id, origin: origin, reply: reply}
	return <-reply
}
