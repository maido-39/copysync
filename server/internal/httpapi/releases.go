package httpapi

import (
	"net/http"
	"os"
	"path/filepath"
)

// Release channel for desktop self-update: `<data>/releases/latest.json` plus
// the release files it names (see scripts/release.sh). Served ONLY to paired
// devices — the same bearer token as the blob channel, over the pinned TLS —
// so the update path carries the pairing's authenticity and is not a public
// download.

// GET /releases/{name}
func (s *Server) handleReleaseFile(w http.ResponseWriter, r *http.Request) {
	if _, ok := s.authBlob(r); !ok {
		writeJSONError(w, http.StatusUnauthorized, "unauthorized", "invalid device token")
		return
	}
	name := safeName(r.PathValue("name"))
	if name == "" {
		http.NotFound(w, r)
		return
	}
	p := filepath.Join(s.releasesDir, name)
	if fi, err := os.Stat(p); err != nil || fi.IsDir() {
		http.NotFound(w, r)
		return
	}
	w.Header().Set("Cache-Control", "no-store")
	if name == "latest.json" {
		w.Header().Set("Content-Type", "application/json")
	}
	http.ServeFile(w, r, p)
}
