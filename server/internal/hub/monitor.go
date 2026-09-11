package hub

import (
	"strings"

	"github.com/syaro/copysync/internal/model"
)

// Admin live-monitor feed (SSE subscribers + a small replay ring).

// MonitorEvent is a live admin-monitor record of a relayed clip. Preview holds
// the inline text when visible (E2E off); E2E clips show only a marker.
type MonitorEvent struct {
	TS      string `json:"ts"`
	Origin  string `json:"origin"`
	Pool    string `json:"pool"`
	Kind    string `json:"kind"`
	Mime    string `json:"mime"`
	Size    int64  `json:"size"`
	Preview string `json:"preview"`
	BlobId  string `json:"blobId,omitempty"`
	E2E     bool   `json:"e2e"`
}

// SubscribeMonitor registers a live subscriber, returning its id, channel, and a
// snapshot of recent events to replay first.
func (h *Hub) SubscribeMonitor() (int, <-chan MonitorEvent, []MonitorEvent) {
	h.monMu.Lock()
	defer h.monMu.Unlock()
	id := h.monSeq
	h.monSeq++
	ch := make(chan MonitorEvent, 64)
	h.monSubs[id] = ch
	return id, ch, append([]MonitorEvent(nil), h.monRecent...)
}

// UnsubscribeMonitor removes a live subscriber.
func (h *Hub) UnsubscribeMonitor(id int) {
	h.monMu.Lock()
	defer h.monMu.Unlock()
	if ch, ok := h.monSubs[id]; ok {
		close(ch)
		delete(h.monSubs, id)
	}
}

func (h *Hub) publishMonitor(ev model.ClipEvent, e2eEnforced bool) {
	// Treat the clip as opaque for preview purposes if it is encrypted OR E2E is
	// enforced server-wide: under enforced E2E no plaintext preview must ever enter
	// the monitor ring / SSE feed, even for a (non-conforming) clip with Enc==nil.
	e2e := ev.Enc != nil || e2eEnforced
	me := MonitorEvent{TS: ev.TS, Origin: h.deviceName(ev.OriginDevice), Pool: h.poolOf(ev.OriginDevice), Size: ev.Size, E2E: e2e}
	if len(ev.Mime) > 0 {
		me.Mime = ev.Mime[0]
	}
	switch {
	case ev.InlineText != "":
		me.Kind = "text"
		if me.E2E {
			me.Preview = "🔒 (E2E ciphertext)"
		} else {
			me.Preview = truncate(ev.InlineText, 16384) // full text (bounded); UI collapses + expands
		}
	case ev.BlobID != "":
		if strings.HasPrefix(me.Mime, "image/") {
			me.Kind = "image"
		} else {
			me.Kind = "file"
		}
		if me.E2E {
			// Under E2E the file NAME is metadata the server should not display
			// either (clients don't encrypt it); keep kind + size only.
			me.Preview = "🔒 (E2E " + me.Kind + ")"
		} else {
			me.Preview = ev.Name
			me.BlobId = string(ev.BlobID)
		}
	default:
		me.Kind = "text"
	}
	h.monMu.Lock()
	h.monRecent = append(h.monRecent, me)
	if len(h.monRecent) > 50 {
		h.monRecent = h.monRecent[len(h.monRecent)-50:]
	}
	for _, ch := range h.monSubs {
		select {
		case ch <- me:
		default: // drop for a slow subscriber
		}
	}
	h.monMu.Unlock()
}

// deviceName resolves a display name through the registry cache (Run goroutine
// only — publishMonitor is called from handleRoute).
func (h *Hub) deviceName(id model.DeviceID) string {
	if d, found := h.device(id); found && d.Name != "" {
		return d.Name
	}
	return string(id)
}

func truncate(s string, n int) string {
	r := []rune(s)
	if len(r) <= n {
		return s
	}
	return string(r[:n]) + "…"
}
