// Package httpapi assembles the single HTTPS listener that serves the admin API,
// the device-pairing endpoints, the WebSocket control channel, the blob channel,
// and the embedded admin SPA.
package httpapi

import (
	"crypto/tls"
	"log/slog"
	"net/http"
	"path/filepath"
	"time"

	"github.com/syaro/copysync/internal/blob"
	"github.com/syaro/copysync/internal/hub"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/store"
	"golang.org/x/time/rate"
)

// Server holds the HTTP API dependencies and builds the router.
type Server struct {
	store *store.Store
	hub   *hub.Hub
	log   *slog.Logger
	now   func() time.Time

	serverID   string
	serverName string
	spkiPin    string
	secret     string
	apiKey     string
	debug      bool // verbose blob-channel logging (COPYSYNC_DEBUG=1)

	wsHandler http.Handler
	webui     http.Handler

	blobStore         *blob.FsBlobStore
	validateBlobToken func(string) (model.Device, bool)
	downloadsDir      string
	releasesDir       string
	kickGC            func() // non-blocking request for an early GC pass (may be nil)

	loginLimiter *ipLimiter
	pairLimiter  *ipLimiter
	spake        spakeSessions // in-flight SPAKE2 pairing exchanges

	blobWaiters *blobWaiters

	// telemetry is a bounded in-memory ring of client-uploaded operational log
	// lines (see telemetry.go). Always on; the default-ON behavior lives on the
	// client, and this store is capped so it cannot leak.
	telemetry *telemetryRing
}

// Config holds what the HTTP server needs at construction time.
type Config struct {
	Store             *store.Store
	Hub               *hub.Hub
	Log               *slog.Logger
	Now               func() time.Time
	ServerID          string
	ServerName        string
	SPKIPin           string
	Secret            string
	APIKey            string
	WSHandler         http.Handler
	WebUI             http.Handler
	BlobStore         *blob.FsBlobStore
	ValidateBlobToken func(string) (model.Device, bool)
	DataDir           string
	// KickGC asks housekeeping for an early blob-GC pass; it must not block.
	KickGC func()
	// Debug enables verbose blob-channel logging (COPYSYNC_DEBUG=1), read once at
	// startup. Lines are prefixed "blob-debug" so they are greppable.
	Debug bool
}

// New creates the HTTP API server.
func New(c Config) *Server {
	now := c.Now
	if now == nil {
		now = time.Now
	}
	// Optional programmatic admin auth. Refuse a too-short key rather than enable
	// a weak credential; the key itself is never logged.
	apiKey := c.APIKey
	if apiKey != "" && len(apiKey) < 24 {
		if c.Log != nil {
			c.Log.Warn("COPYSYNC_API_KEY ignored: too short (need at least 24 chars)")
		}
		apiKey = ""
	}
	if apiKey != "" && c.Log != nil {
		c.Log.Info("API-key admin auth enabled")
	}
	return &Server{
		store:             c.Store,
		hub:               c.Hub,
		log:               c.Log,
		now:               now,
		serverID:          c.ServerID,
		serverName:        c.ServerName,
		spkiPin:           c.SPKIPin,
		secret:            c.Secret,
		apiKey:            apiKey,
		debug:             c.Debug,
		wsHandler:         c.WSHandler,
		webui:             c.WebUI,
		blobStore:         c.BlobStore,
		validateBlobToken: c.ValidateBlobToken,
		downloadsDir:      filepath.Join(c.DataDir, "downloads"),
		releasesDir:       filepath.Join(c.DataDir, "releases"),
		kickGC:            c.KickGC,
		loginLimiter:      newIPLimiter(rate.Every(2*time.Second), 5),
		pairLimiter:       newIPLimiter(rate.Every(2*time.Second), 5),
		blobWaiters:       newBlobWaiters(),
		telemetry:         newTelemetryRing(telemetryCap),
	}
}

// dbgBlob emits a greppable verbose blob-channel line when debug is enabled.
// The P0 ACL-persistence bug produced zero server log lines under COPYSYNC_DEBUG=1;
// these lines make blob PUT/GET/auth outcomes diagnosable.
func (s *Server) dbgBlob(event string, args ...any) {
	if !s.debug || s.log == nil {
		return
	}
	s.log.Info("blob-debug "+event, args...)
}

// Handler builds the root http.Handler.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()

	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		_, _ = w.Write([]byte("ok"))
	})

	// Real-time control channel + content-addressed blob channel.
	mux.Handle("GET /ws", s.wsHandler)
	mux.HandleFunc("PUT /blob/{id}", s.handleBlobPut)
	mux.HandleFunc("GET /blob/{id}", s.handleBlobGet)
	mux.HandleFunc("HEAD /blob/{id}", s.handleBlobGet)

	// Client telemetry ingest (device-token auth, inside the handler).
	mux.HandleFunc("POST /telemetry", s.handleTelemetryIngest)

	// Device pairing (public, rate-limited).
	mux.HandleFunc("GET /pair/serverinfo", s.handleServerInfo)
	mux.HandleFunc("POST /pair/claim", s.handlePairClaim)
	mux.HandleFunc("POST /pair/spake2/start", s.handleSpakeStart)
	mux.HandleFunc("POST /pair/spake2/finish", s.handleSpakeFinish)

	// Admin authentication.
	mux.HandleFunc("POST /admin/login", s.handleLogin)
	mux.HandleFunc("POST /admin/logout", s.requireSession(s.handleLogout))
	mux.HandleFunc("POST /admin/password", s.requireSession(s.handlePassword))
	mux.HandleFunc("GET /admin/me", s.requireSession(s.handleMe))

	// Admin resources (blocked until the first-run password change is done).
	mux.HandleFunc("GET /admin/devices", s.requireAdmin(s.handleListDevices))
	mux.HandleFunc("DELETE /admin/devices/{id}", s.requireAdmin(s.handleDeleteDevice))
	mux.HandleFunc("POST /admin/pairing", s.requireAdmin(s.handleCreatePairing))
	mux.HandleFunc("GET /admin/settings", s.requireAdmin(s.handleGetSettings))
	mux.HandleFunc("PUT /admin/settings", s.requireAdmin(s.handlePutSettings))
	mux.HandleFunc("POST /admin/broadcast", s.requireAdmin(s.handleBroadcast))
	mux.HandleFunc("GET /admin/monitor/stream", s.requireAdmin(s.handleMonitorStream))
	mux.HandleFunc("GET /admin/monitor/activity", s.requireAdmin(s.handleActivity))
	mux.HandleFunc("GET /admin/monitor/blob/{id}", s.requireAdmin(s.handleMonitorBlob))
	mux.HandleFunc("GET /admin/telemetry", s.requireAdmin(s.handleAdminTelemetry))

	// File hosting: public download endpoints (gated by the DownloadsEnabled
	// setting) + admin management (list / upload / delete).
	mux.HandleFunc("GET /releases/{name}", s.handleReleaseFile)
	mux.HandleFunc("GET /downloads/{$}", s.handleDownloadsIndex)
	mux.HandleFunc("GET /downloads/{name}", s.handleDownloadFile)
	mux.HandleFunc("GET /admin/downloads", s.requireAdmin(s.handleAdminDownloadsList))
	mux.HandleFunc("POST /admin/downloads", s.requireAdmin(s.handleAdminDownloadUpload))
	mux.HandleFunc("DELETE /admin/downloads/{name}", s.requireAdmin(s.handleAdminDownloadDelete))

	// Admin SPA + static assets (catch-all GET).
	mux.Handle("GET /", s.webui)

	return s.recoverer(securityHeaders(mux))
}

// TLSConfig builds a tls.Config from the server's self-signed certificate.
func TLSConfig(cert tls.Certificate) *tls.Config {
	return &tls.Config{
		Certificates: []tls.Certificate{cert},
		MinVersion:   tls.VersionTLS12,
		NextProtos:   []string{"http/1.1"},
	}
}
