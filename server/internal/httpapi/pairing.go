package httpapi

import (
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"net"
	"net/http"
	"sync"
	"time"

	qrcode "github.com/skip2/go-qrcode"
	"github.com/syaro/copysync/internal/auth"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
	"github.com/syaro/copysync/internal/spake2"
	"github.com/syaro/copysync/internal/store"
)

// PairPayload is everything a new device needs to connect. It is shown as a QR
// code in the admin UI and can also be entered manually.
type PairPayload struct {
	ServerID   string `json:"serverId"`
	ServerName string `json:"serverName"`
	Host       string `json:"host"`
	Port       string `json:"port"`
	SPKIPin    string `json:"spkiPin"`
	OTP        string `json:"otp"`
}

// handleServerInfo (public) lets a device confirm the server identity and pin.
func (s *Server) handleServerInfo(w http.ResponseWriter, r *http.Request) {
	if !s.pairLimiter.allow(r) {
		writeJSONError(w, http.StatusTooManyRequests, "rate_limited", "slow down")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"serverId":   s.serverID,
		"serverName": s.serverName,
		"spkiPin":    s.spkiPin,
		"proto":      protocol.Proto,
	})
}

// handleCreatePairing (admin) generates a single-use OTP and a QR payload.
func (s *Server) handleCreatePairing(w http.ResponseWriter, r *http.Request) {
	settings, _ := s.store.GetSettings()
	now := s.now()
	// Code = "<nameplate>-<secret>": the 3-digit nameplate is public and only
	// selects the pairing session for SPAKE2; the 8-digit secret is the
	// password. Legacy pinned claims send the whole string, which is the key.
	nameplate := newNameplate()
	for i := 0; i < 20; i++ {
		if _, live, _ := s.store.GetPairingByNameplate(nameplate, now); !live {
			break
		}
		nameplate = newNameplate()
	}
	code := nameplate + "-" + auth.NewOTP(8)
	pc := model.PairingCode{
		Code:      code,
		Nameplate: nameplate,
		CreatedAt: now,
		ExpiresAt: now.Add(time.Duration(settings.PairingCodeTTLSeconds) * time.Second),
	}
	if err := s.store.PutPairing(pc); err != nil {
		writeJSONError(w, http.StatusInternalServerError, "internal", "could not create pairing code")
		return
	}
	host, port := splitHostPortDefault(r.Host, "8443")
	payload := PairPayload{
		ServerID:   s.serverID,
		ServerName: s.serverName,
		Host:       host,
		Port:       port,
		SPKIPin:    s.spkiPin,
		OTP:        code,
	}
	payloadJSON, _ := json.Marshal(payload)
	qrDataURI := ""
	if png, err := qrcode.Encode(string(payloadJSON), qrcode.Medium, 320); err == nil {
		qrDataURI = "data:image/png;base64," + base64.StdEncoding.EncodeToString(png)
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"otp":       code,
		"expiresAt": pc.ExpiresAt,
		"payload":   payload,
		"qr":        qrDataURI,
	})
}

// handlePairClaim (public) redeems an OTP and issues a device token.
func (s *Server) handlePairClaim(w http.ResponseWriter, r *http.Request) {
	if !s.pairLimiter.allow(r) {
		writeJSONError(w, http.StatusTooManyRequests, "rate_limited", "slow down")
		return
	}
	var req struct {
		OTP        string         `json:"otp"`
		DeviceName string         `json:"deviceName"`
		Platform   model.Platform `json:"platform"`
		PubKey     string         `json:"pubkey,omitempty"`
	}
	if err := decodeJSON(w, r, &req); err != nil {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "invalid body")
		return
	}
	if req.OTP == "" || req.DeviceName == "" {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "otp and deviceName are required")
		return
	}
	now := s.now()
	deviceID := model.DeviceID(auth.NewID("dev"))
	token := auth.GenerateToken()
	dev := model.Device{
		ID:         deviceID,
		Name:       req.DeviceName,
		Platform:   req.Platform,
		CreatedAt:  now,
		LastSeenAt: now,
	}
	tok := model.TokenRecord{
		DeviceID:  deviceID,
		TokenHash: auth.HashToken(s.secret, token),
		IssuedAt:  now,
	}
	if err := s.store.ClaimPairing(req.OTP, now, dev, tok); err != nil {
		switch {
		case errors.Is(err, store.ErrPairingInvalid):
			writeJSONError(w, http.StatusGone, "pairing_invalid", "code is invalid, expired, or already used")
		case errors.Is(err, store.ErrNameTaken):
			writeJSONError(w, http.StatusConflict, "name_taken", "device name already in use")
		default:
			writeJSONError(w, http.StatusInternalServerError, "internal", "pairing failed")
		}
		return
	}
	s.log.Info("device paired", "method", "claim", "device", deviceID, "name", req.DeviceName)
	settings, _ := s.store.GetSettings()
	writeJSON(w, http.StatusOK, map[string]any{
		"deviceId":   deviceID,
		"token":      token, // returned exactly once; only the HMAC is stored
		"serverId":   s.serverID,
		"serverName": s.serverName,
		"e2e":        settings.E2EEnabled,
	})
}

// ---------------------------------------------------------------------------
// SPAKE2 pairing (RFC 9382): learn the server's SPKI pin without trust-on-first-use.
//
//	POST /pair/spake2/start  {nameplate, deviceName, pA}   → {sid, serverId, pB, confB}
//	POST /pair/spake2/finish {sid, confA, platform}         → {sealed}  (AES-128-GCM under Ke)
//
// The pairing code's secret is the SPAKE2 password: an on-path attacker on the
// unpinned TLS connection can neither pass key confirmation nor read the sealed
// result (device token + SPKI pin), and learns nothing about the code beyond
// one online guess per attempt. Three failed confirmations burn the code.

// newNameplate is the 3-digit public prefix of a pairing code (auth.NewOTP
// silently widens anything under 4 digits, so it is generated here).
func newNameplate() string {
	n, _ := rand.Int(rand.Reader, big.NewInt(1000))
	return fmt.Sprintf("%03d", n.Int64())
}

type spakeSession struct {
	keys       *spake2.Keys
	code       string
	nameplate  string
	deviceName string
	created    time.Time
}

type spakeSessions struct {
	mu     sync.Mutex
	m      map[string]*spakeSession
	fail   map[string]int // failed confirmations per pairing code
	starts map[string]int // exchanges started per pairing code
}

const (
	spakeSessionTTL  = 90 * time.Second
	spakeMaxSessions = 64
	// spakeMaxFailures burns a code after this many bad confA.
	spakeMaxFailures = 3
	// spakeMaxStarts burns a code after this many /start exchanges. Every /start
	// hands the caller a confB it can test ONE password guess against offline, so
	// starts — not failed finishes — are the real unit of online guessing (an
	// honest client with a wrong code never reaches /finish at all). A legitimate
	// user gets a few retries; the admin mints a new code after that.
	spakeMaxStarts = 5
	// spakeMaxPerCode bounds in-flight sessions for one code so one caller cannot
	// fill the global table against everyone else.
	spakeMaxPerCode = 3
)

// put registers a session; it returns (ok, burn): !ok when the tables are
// full for this code / globally, burn when the code has been started too often.
func (ss *spakeSessions) put(sid string, sess *spakeSession, now time.Time) (ok, burn bool) {
	ss.mu.Lock()
	defer ss.mu.Unlock()
	if ss.m == nil {
		ss.m = make(map[string]*spakeSession)
		ss.fail = make(map[string]int)
		ss.starts = make(map[string]int)
	}
	perCode := 0
	for k, v := range ss.m {
		if now.Sub(v.created) > spakeSessionTTL {
			delete(ss.m, k)
			continue
		}
		if v.code == sess.code {
			perCode++
		}
	}
	ss.starts[sess.code]++
	if ss.starts[sess.code] > spakeMaxStarts {
		delete(ss.starts, sess.code)
		return false, true
	}
	if len(ss.m) >= spakeMaxSessions || perCode >= spakeMaxPerCode {
		return false, false
	}
	ss.m[sid] = sess
	return true, false
}

// forget drops the bookkeeping for a consumed code.
func (ss *spakeSessions) forget(code string) {
	ss.mu.Lock()
	defer ss.mu.Unlock()
	delete(ss.fail, code)
	delete(ss.starts, code)
	for k, v := range ss.m {
		if v.code == code {
			delete(ss.m, k)
		}
	}
}

// take removes and returns the session (one shot).
func (ss *spakeSessions) take(sid string, now time.Time) (*spakeSession, bool) {
	ss.mu.Lock()
	defer ss.mu.Unlock()
	sess, ok := ss.m[sid]
	if !ok {
		return nil, false
	}
	delete(ss.m, sid)
	if now.Sub(sess.created) > spakeSessionTTL {
		return nil, false
	}
	return sess, true
}

// failed bumps the failure count for a code and reports whether it must burn.
func (ss *spakeSessions) failed(code string) bool {
	ss.mu.Lock()
	defer ss.mu.Unlock()
	if ss.fail == nil {
		ss.fail = make(map[string]int)
	}
	ss.fail[code]++
	if ss.fail[code] >= spakeMaxFailures {
		delete(ss.fail, code)
		return true
	}
	return false
}

func (s *Server) handleSpakeStart(w http.ResponseWriter, r *http.Request) {
	if !s.pairLimiter.allow(r) {
		writeJSONError(w, http.StatusTooManyRequests, "rate_limited", "slow down")
		return
	}
	var req struct {
		Nameplate  string `json:"nameplate"`
		DeviceName string `json:"deviceName"`
		PA         string `json:"pA"`
	}
	if err := decodeJSON(w, r, &req); err != nil || req.Nameplate == "" || req.DeviceName == "" || req.PA == "" {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "nameplate, deviceName and pA are required")
		return
	}
	pA, err := base64.StdEncoding.DecodeString(req.PA)
	if err != nil {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "pA must be base64")
		return
	}
	now := s.now()
	pc, live, err := s.store.GetPairingByNameplate(req.Nameplate, now)
	if err != nil || !live {
		writeJSONError(w, http.StatusGone, "pairing_invalid", "code is invalid, expired, or already used")
		return
	}
	wv := spake2.W(pc.Secret(), s.serverID, pc.Nameplate)
	st, err := spake2.Start(spake2.RoleB, []byte(req.DeviceName), []byte(s.serverID), wv)
	if err != nil {
		writeJSONError(w, http.StatusInternalServerError, "internal", "pairing failed")
		return
	}
	keys, err := st.Finish(pA)
	if err != nil {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "pA is not a valid point")
		return
	}
	sid := auth.NewID("sp")
	ok, burn := s.spake.put(sid, &spakeSession{keys: keys, code: pc.Code, nameplate: pc.Nameplate, deviceName: req.DeviceName, created: now}, now)
	if burn {
		_ = s.store.BurnPairing(pc.Code, now)
		s.log.Warn("pairing code burnt after too many SPAKE2 attempts", "nameplate", pc.Nameplate, "starts", spakeMaxStarts)
		writeJSONError(w, http.StatusGone, "pairing_invalid", "code is invalid, expired, or already used")
		return
	}
	if !ok {
		writeJSONError(w, http.StatusTooManyRequests, "rate_limited", "too many pairing sessions in flight")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"sid":      sid,
		"serverId": s.serverID,
		"pB":       base64.StdEncoding.EncodeToString(st.Msg()),
		"confB":    base64.StdEncoding.EncodeToString(keys.ConfB),
	})
}

func (s *Server) handleSpakeFinish(w http.ResponseWriter, r *http.Request) {
	if !s.pairLimiter.allow(r) {
		writeJSONError(w, http.StatusTooManyRequests, "rate_limited", "slow down")
		return
	}
	var req struct {
		SID      string         `json:"sid"`
		ConfA    string         `json:"confA"`
		Platform model.Platform `json:"platform"`
	}
	if err := decodeJSON(w, r, &req); err != nil || req.SID == "" || req.ConfA == "" {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "sid and confA are required")
		return
	}
	confA, err := base64.StdEncoding.DecodeString(req.ConfA)
	if err != nil {
		writeJSONError(w, http.StatusBadRequest, "bad_request", "confA must be base64")
		return
	}
	now := s.now()
	sess, ok := s.spake.take(req.SID, now)
	if !ok {
		writeJSONError(w, http.StatusGone, "pairing_invalid", "pairing session expired; start again")
		return
	}
	if err := sess.keys.Verify(spake2.RoleB, confA); err != nil {
		if s.spake.failed(sess.code) {
			_ = s.store.BurnPairing(sess.code, now)
			s.log.Warn("pairing code burnt after repeated failed SPAKE2 confirmations", "nameplate", sess.nameplate)
		}
		writeJSONError(w, http.StatusUnauthorized, "pairing_invalid", "key confirmation failed (wrong code?)")
		return
	}
	deviceID := model.DeviceID(auth.NewID("dev"))
	token := auth.GenerateToken()
	dev := model.Device{ID: deviceID, Name: sess.deviceName, Platform: req.Platform, CreatedAt: now, LastSeenAt: now}
	tok := model.TokenRecord{DeviceID: deviceID, TokenHash: auth.HashToken(s.secret, token), IssuedAt: now}
	if err := s.store.ClaimPairing(sess.code, now, dev, tok); err != nil {
		switch {
		case errors.Is(err, store.ErrPairingInvalid):
			writeJSONError(w, http.StatusGone, "pairing_invalid", "code is invalid, expired, or already used")
		case errors.Is(err, store.ErrNameTaken):
			writeJSONError(w, http.StatusConflict, "name_taken", "device name already in use")
		default:
			writeJSONError(w, http.StatusInternalServerError, "internal", "pairing failed")
		}
		return
	}
	s.spake.forget(sess.code)
	s.log.Info("device paired", "method", "spake2", "device", deviceID, "name", sess.deviceName)
	settings, _ := s.store.GetSettings()
	plain, _ := json.Marshal(map[string]any{
		"deviceId":   deviceID,
		"token":      token,
		"serverId":   s.serverID,
		"serverName": s.serverName,
		"spkiPin":    s.spkiPin,
		"e2e":        settings.E2EEnabled,
	})
	sealed, err := spake2.SealResult(sess.keys.Ke, []byte(req.SID), plain)
	if err != nil {
		writeJSONError(w, http.StatusInternalServerError, "internal", "pairing failed")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"sealed": base64.StdEncoding.EncodeToString(sealed)})
}

func splitHostPortDefault(hostport, defPort string) (host, port string) {
	h, p, err := net.SplitHostPort(hostport)
	if err != nil {
		return hostport, defPort
	}
	return h, p
}
