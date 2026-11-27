package httpapi

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/spake2"
	"github.com/syaro/copysync/internal/store"
	"golang.org/x/time/rate"
)

func newPairingServer(t *testing.T) (*Server, *store.Store) {
	t.Helper()
	st, err := store.Open(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = st.Close() })
	s := New(Config{
		Store: st, Log: slog.New(slog.NewTextHandler(bytes.NewBuffer(nil), nil)),
		ServerID: "srv_test", ServerName: "T", SPKIPin: "PIN+base64==", Secret: "secret",
		WSHandler: http.NotFoundHandler(), WebUI: http.NotFoundHandler(),
	})
	s.pairLimiter = newIPLimiter(rate.Every(time.Microsecond), 10_000) // not under test here
	return s, st
}

func postJSON(t *testing.T, h http.Handler, path string, body any) (int, map[string]any) {
	t.Helper()
	b, _ := json.Marshal(body)
	req := httptest.NewRequest(http.MethodPost, path, bytes.NewReader(b))
	req.Header.Set("Content-Type", "application/json")
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	var out map[string]any
	_ = json.Unmarshal(rr.Body.Bytes(), &out)
	return rr.Code, out
}

func mintCode(t *testing.T, st *store.Store, nameplate, secret string) string {
	t.Helper()
	now := time.Now()
	code := nameplate + "-" + secret
	if err := st.PutPairing(model.PairingCode{Code: code, Nameplate: nameplate, CreatedAt: now, ExpiresAt: now.Add(time.Minute)}); err != nil {
		t.Fatal(err)
	}
	return code
}

// runClient performs the device side of the exchange with the given code.
func runClient(t *testing.T, h http.Handler, nameplate, secret, name string) (int, map[string]any, *spake2.Keys, string) {
	t.Helper()
	w := spake2.W(secret, "srv_test", nameplate)
	st, err := spake2.Start(spake2.RoleA, []byte(name), []byte("srv_test"), w)
	if err != nil {
		t.Fatal(err)
	}
	code, resp := postJSON(t, h, "/pair/spake2/start", map[string]string{"nameplate": nameplate, "deviceName": name, "pA": base64.StdEncoding.EncodeToString(st.Msg())})
	if code != http.StatusOK {
		return code, resp, nil, ""
	}
	pB, _ := base64.StdEncoding.DecodeString(resp["pB"].(string))
	keys, err := st.Finish(pB)
	if err != nil {
		t.Fatal(err)
	}
	confB, _ := base64.StdEncoding.DecodeString(resp["confB"].(string))
	if err := keys.Verify(spake2.RoleA, confB); err != nil {
		return -1, resp, keys, resp["sid"].(string) // server failed OUR check
	}
	sid := resp["sid"].(string)
	code, fin := postJSON(t, h, "/pair/spake2/finish", map[string]string{"sid": sid, "confA": base64.StdEncoding.EncodeToString(keys.ConfA), "platform": "linux"})
	return code, fin, keys, sid
}

func TestSpake2PairingHappyPath(t *testing.T) {
	s, st := newPairingServer(t)
	h := s.Handler()
	mintCode(t, st, "042", "12345678")
	code, fin, keys, sid := runClient(t, h, "042", "12345678", "laptop")
	if code != http.StatusOK {
		t.Fatalf("finish: %d %v", code, fin)
	}
	sealed, _ := base64.StdEncoding.DecodeString(fin["sealed"].(string))
	plain, err := spake2.OpenResult(keys.Ke, []byte(sid), sealed)
	if err != nil {
		t.Fatal(err)
	}
	var r map[string]any
	_ = json.Unmarshal(plain, &r)
	if r["spkiPin"] != "PIN+base64==" || r["token"] == "" || r["deviceId"] == "" {
		t.Fatalf("result = %v", r)
	}
	// The code is consumed: a second run is refused.
	if c, _, _, _ := runClient(t, h, "042", "12345678", "laptop2"); c != http.StatusGone {
		t.Fatalf("reused code accepted: %d", c)
	}
	// The device exists.
	devs, _ := st.ListDevices()
	if len(devs) != 1 || devs[0].Name != "laptop" {
		t.Fatalf("devices = %v", devs)
	}
}

func TestSpake2WrongCodeFailsAndBurns(t *testing.T) {
	s, st := newPairingServer(t)
	h := s.Handler()
	mintCode(t, st, "777", "12345678")
	// A wrong secret: the SERVER's confirmation fails on our side (we never
	// send confA), so nothing leaks; and if we did send a confA, it is rejected.
	for i := 0; i < spakeMaxFailures; i++ {
		code, _, keys, sid := runClient(t, h, "777", "00000000", "evil")
		if code != -1 {
			t.Fatalf("attempt %d: wrong code passed server confirmation (%d)", i, code)
		}
		// Push a bogus confA anyway → 401, counted against the code.
		c, _ := postJSON(t, h, "/pair/spake2/finish", map[string]string{"sid": sid, "confA": base64.StdEncoding.EncodeToString(keys.ConfA), "platform": "linux"})
		if c != http.StatusUnauthorized {
			t.Fatalf("attempt %d: bogus confA → %d", i, c)
		}
	}
	// Burnt after spakeMaxFailures: even the right secret is now refused.
	if c, _, _, _ := runClient(t, h, "777", "12345678", "late"); c != http.StatusGone {
		t.Fatalf("burnt code still usable: %d", c)
	}
	// A session id cannot be replayed.
	if c, _ := postJSON(t, h, "/pair/spake2/finish", map[string]string{"sid": "sp_nonexistent", "confA": "AA==", "platform": "linux"}); c != http.StatusGone {
		t.Fatalf("unknown sid → %d", c)
	}
}

// The real guessing pattern never reaches /finish: a wrong-code client checks
// confB and gives up. Starts alone must therefore burn the code.
func TestSpake2TooManyStartsBurns(t *testing.T) {
	s, st := newPairingServer(t)
	h := s.Handler()
	mintCode(t, st, "555", "12345678")
	// The first spakeMaxPerCode abandoned sessions fail our confB check (-1);
	// further starts within the TTL are refused 429 — but every one of them
	// still counts toward the burn.
	for i := 0; i < spakeMaxStarts; i++ {
		code, _, _, _ := runClient(t, h, "555", "99999999", "guesser")
		if i < spakeMaxPerCode && code != -1 {
			t.Fatalf("start %d: %d", i, code)
		}
		if i >= spakeMaxPerCode && code != http.StatusTooManyRequests {
			t.Fatalf("start %d: %d, want 429 (per-code cap)", i, code)
		}
	}
	// Start #spakeMaxStarts+1 → burnt (410), and the right code is refused too.
	if code, _, _, _ := runClient(t, h, "555", "99999999", "guesser"); code != http.StatusGone {
		t.Fatalf("after %d starts expected 410, got %d", spakeMaxStarts, code)
	}
	if code, _, _, _ := runClient(t, h, "555", "12345678", "honest"); code != http.StatusGone {
		t.Fatalf("burnt code still usable: %d", code)
	}
}

func TestSpake2PerCodeSessionCap(t *testing.T) {
	s, st := newPairingServer(t)
	h := s.Handler()
	mintCode(t, st, "321", "12345678")
	// spakeMaxPerCode abandoned starts fill this code's slots; the next is 429.
	for i := 0; i < spakeMaxPerCode; i++ {
		w := spake2.W("12345678", "srv_test", "321")
		cl, _ := spake2.Start(spake2.RoleA, []byte("x"), []byte("srv_test"), w)
		if c, _ := postJSON(t, h, "/pair/spake2/start", map[string]string{"nameplate": "321", "deviceName": "x", "pA": base64.StdEncoding.EncodeToString(cl.Msg())}); c != http.StatusOK {
			t.Fatalf("start %d: %d", i, c)
		}
	}
	w := spake2.W("12345678", "srv_test", "321")
	cl, _ := spake2.Start(spake2.RoleA, []byte("x"), []byte("srv_test"), w)
	if c, _ := postJSON(t, h, "/pair/spake2/start", map[string]string{"nameplate": "321", "deviceName": "x", "pA": base64.StdEncoding.EncodeToString(cl.Msg())}); c != http.StatusTooManyRequests {
		t.Fatalf("per-code cap not enforced: %d", c)
	}
}

func TestNameplateIsThreeDigits(t *testing.T) {
	for i := 0; i < 50; i++ {
		n := newNameplate()
		if len(n) != 3 {
			t.Fatalf("nameplate %q", n)
		}
	}
}

func TestLegacyClaimAcceptsFullCode(t *testing.T) {
	s, st := newPairingServer(t)
	h := s.Handler()
	code := mintCode(t, st, "100", "87654321")
	c, resp := postJSON(t, h, "/pair/claim", map[string]string{"otp": code, "deviceName": "old", "platform": "linux"})
	if c != http.StatusOK || resp["token"] == "" {
		t.Fatalf("legacy claim with full code: %d %v", c, resp)
	}
}

func TestReleaseChannelNeedsADeviceToken(t *testing.T) {
	s, _ := newPairingServer(t)
	dir := t.TempDir()
	s.releasesDir = dir
	if err := os.WriteFile(filepath.Join(dir, "latest.json"), []byte(`{"version":"9.9.9"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	s.validateBlobToken = func(tok string) (model.Device, bool) { return model.Device{ID: "d"}, tok == "good" }
	h := s.Handler()
	get := func(path, tok string) *httptest.ResponseRecorder {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		if tok != "" {
			req.Header.Set("Authorization", "Bearer "+tok)
		}
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req)
		return rr
	}
	if rr := get("/releases/latest.json", ""); rr.Code != http.StatusUnauthorized {
		t.Fatalf("no token → %d", rr.Code)
	}
	if rr := get("/releases/latest.json", "bad"); rr.Code != http.StatusUnauthorized {
		t.Fatalf("bad token → %d", rr.Code)
	}
	if rr := get("/releases/latest.json", "good"); rr.Code != http.StatusOK || !strings.Contains(rr.Body.String(), "9.9.9") {
		t.Fatalf("good token → %d %q", rr.Code, rr.Body.String())
	}
	if rr := get("/releases/..%2Fcopysync.db", "good"); rr.Code != http.StatusNotFound {
		t.Fatalf("traversal → %d", rr.Code)
	}
}
