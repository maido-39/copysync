// Package spake2 implements SPAKE2 (RFC 9382) over P-256 with SHA-256,
// HKDF-SHA256 and HMAC-SHA256 — the "SPAKE2-P256-SHA256-HKDF-HMAC" ciphersuite,
// checked against the RFC's test vectors in spake2_test.go.
//
// CopySync uses it for pairing: the one-time pairing code is the password, so
// the device learns the server's SPKI pin over an UNAUTHENTICATED TLS connection
// without any trust-on-first-use — an on-path attacker who does not know the
// code can neither impersonate the server (key confirmation fails) nor learn the
// code from the exchange (one online guess per attempt, rate-limited).
//
// The same bytes are produced by the Rust core (`copysync_core::spake2`) and the
// Android client (`Spake2.kt`); the three are held to shared vectors in
// testdata/protocol-vectors.json.
package spake2

import (
	"crypto/aes"
	"crypto/cipher"
	"crypto/elliptic"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"
	"math/big"

	"golang.org/x/crypto/argon2"
	"golang.org/x/crypto/hkdf"
)

// Role selects which RFC 9382 party this side plays. A (the device) sends pA =
// w·M + x·G; B (the server) sends pB = w·N + y·G.
type Role int

const (
	RoleA Role = iota
	RoleB
)

var (
	curve = elliptic.P256()
	order = curve.Params().N
	// RFC 9382 §4, P-256 points M and N (compressed SEC1).
	mX, mY = mustDecompress("02886e2f97ace46e55ba9dd7242579f2993b64e16ef3dcab95afd497333d8fa12f")
	nX, nY = mustDecompress("03d8bbd6c639c62937b04d997f38c3770719c629d7014d49a24b4f98baa1292b49")
)

func mustDecompress(h string) (*big.Int, *big.Int) {
	b, err := hex.DecodeString(h)
	if err != nil {
		panic(err)
	}
	x, y := elliptic.UnmarshalCompressed(curve, b) //nolint:staticcheck // RFC point constants
	if x == nil {
		panic("spake2: bad constant point")
	}
	return x, y
}

// ErrBadPoint is returned for a peer message that is not a valid P-256 point.
var ErrBadPoint = errors.New("spake2: peer message is not a valid curve point")

// ErrConfirm is returned when the peer's key-confirmation MAC does not verify.
var ErrConfirm = errors.New("spake2: key confirmation failed (wrong pairing code?)")

// Keys is the result of a completed exchange.
type Keys struct {
	// Ke is the 16-byte shared secret (encrypt the pairing result with it).
	Ke []byte
	// ConfA / ConfB are the key-confirmation MACs each side sends (A sends
	// ConfA, B sends ConfB); verify the peer's with Keys.Verify.
	ConfA, ConfB []byte
	// TT is the transcript (exposed for the vectors).
	TT []byte
	// KcA, KcB, Ka are exposed for the vectors only.
	KcA, KcB, Ka []byte
}

// Verify checks the confirmation MAC received from the peer of role `self`.
func (k *Keys) Verify(self Role, peerConf []byte) error {
	want := k.ConfB
	if self == RoleB {
		want = k.ConfA
	}
	if subtle.ConstantTimeCompare(want, peerConf) != 1 {
		return ErrConfirm
	}
	return nil
}

// State is one party's in-flight exchange.
type State struct {
	role     Role
	idA, idB []byte
	w        *big.Int
	x        *big.Int // our ephemeral scalar
	msg      []byte   // our pA/pB, uncompressed SEC1
}

// Msg is this side's public message (pA for A, pB for B), 65 bytes uncompressed.
func (s *State) Msg() []byte { return s.msg }

// Start begins an exchange with a fresh random ephemeral scalar. idA/idB are the
// party identities (may be empty), w the password-derived scalar (see W).
func Start(role Role, idA, idB []byte, w *big.Int) (*State, error) {
	return startWith(role, idA, idB, w, rand.Reader)
}

func startWith(role Role, idA, idB []byte, w *big.Int, rnd io.Reader) (*State, error) {
	if w == nil || w.Sign() <= 0 || w.Cmp(order) >= 0 {
		return nil, errors.New("spake2: w out of range")
	}
	x, err := randScalar(rnd)
	if err != nil {
		return nil, err
	}
	return StartScalar(role, idA, idB, w, x), nil
}

// StartScalar is Start with an explicit ephemeral scalar — ONLY for test
// vectors (a reused x breaks the protocol's security).
func StartScalar(role Role, idA, idB []byte, w, x *big.Int) *State {
	bx, by := mX, mY // A blinds with M, B with N
	if role == RoleB {
		bx, by = nX, nY
	}
	wx, wy := curve.ScalarMult(bx, by, pad32(w))
	gx, gy := curve.ScalarBaseMult(pad32(x))
	px, py := curve.Add(wx, wy, gx, gy)
	return &State{
		role: role, idA: append([]byte(nil), idA...), idB: append([]byte(nil), idB...),
		w: new(big.Int).Set(w), x: new(big.Int).Set(x),
		msg: elliptic.Marshal(curve, px, py), //nolint:staticcheck
	}
}

// Finish consumes the peer's message and derives the keys. Neither party has
// authenticated anything yet: the caller MUST verify the peer's confirmation
// MAC (Keys.Verify) before using Ke.
func (s *State) Finish(peer []byte) (*Keys, error) {
	px, py := elliptic.Unmarshal(curve, peer) //nolint:staticcheck
	if px == nil {
		return nil, ErrBadPoint
	}
	// K = x · (peer − w·Blind_peer), Blind_peer = N when we are A, M when we are B.
	bx, by := nX, nY
	if s.role == RoleB {
		bx, by = mX, mY
	}
	wx, wy := curve.ScalarMult(bx, by, pad32(s.w))
	// negate: (x, p − y)
	negY := new(big.Int).Sub(curve.Params().P, wy)
	dx, dy := curve.Add(px, py, wx, negY)
	if dx.Sign() == 0 && dy.Sign() == 0 {
		return nil, ErrBadPoint
	}
	kx, ky := curve.ScalarMult(dx, dy, pad32(s.x))
	k := elliptic.Marshal(curve, kx, ky) //nolint:staticcheck
	var pA, pB []byte
	if s.role == RoleA {
		pA, pB = s.msg, peer
	} else {
		pA, pB = peer, s.msg
	}
	return derive(s.idA, s.idB, pA, pB, k, s.w), nil
}

// derive builds TT and the key schedule (RFC 9382 §3.3, §4).
func derive(idA, idB, pA, pB, k []byte, w *big.Int) *Keys {
	var tt []byte
	for _, f := range [][]byte{idA, idB, pA, pB, k, pad32(w)} {
		var l [8]byte
		binary.LittleEndian.PutUint64(l[:], uint64(len(f)))
		tt = append(tt, l[:]...)
		tt = append(tt, f...)
	}
	h := sha256.Sum256(tt)
	ke, ka := h[:16], h[16:]
	kc := make([]byte, 32)
	if _, err := io.ReadFull(hkdf.New(sha256.New, ka, nil, []byte("ConfirmationKeys")), kc); err != nil {
		panic(err) // HKDF cannot fail for 32 bytes
	}
	kcA, kcB := kc[:16], kc[16:]
	return &Keys{
		Ke: ke, Ka: ka, KcA: kcA, KcB: kcB, TT: tt,
		ConfA: mac(kcA, tt), ConfB: mac(kcB, tt),
	}
}

func mac(key, msg []byte) []byte {
	m := hmac.New(sha256.New, key)
	m.Write(msg)
	return m.Sum(nil)
}

func pad32(v *big.Int) []byte {
	b := v.Bytes()
	if len(b) >= 32 {
		return b
	}
	out := make([]byte, 32)
	copy(out[32-len(b):], b)
	return out
}

func randScalar(rnd io.Reader) (*big.Int, error) {
	for {
		b := make([]byte, 32)
		if _, err := io.ReadFull(rnd, b); err != nil {
			return nil, err
		}
		x := new(big.Int).SetBytes(b)
		if x.Sign() > 0 && x.Cmp(order) < 0 {
			return x, nil
		}
	}
}

// SealResult encrypts the pairing result under the shared secret Ke:
// AES-128-GCM, `nonce(12) ‖ ciphertext‖tag`, with aad (the session id) bound.
func SealResult(ke, aad, plain []byte) ([]byte, error) {
	g, err := gcm(ke)
	if err != nil {
		return nil, err
	}
	nonce := make([]byte, g.NonceSize())
	if _, err := io.ReadFull(rand.Reader, nonce); err != nil {
		return nil, err
	}
	return g.Seal(nonce, nonce, plain, aad), nil
}

// OpenResult reverses SealResult.
func OpenResult(ke, aad, raw []byte) ([]byte, error) {
	g, err := gcm(ke)
	if err != nil {
		return nil, err
	}
	if len(raw) < g.NonceSize() {
		return nil, errors.New("spake2: sealed result too short")
	}
	return g.Open(nil, raw[:g.NonceSize()], raw[g.NonceSize():], aad)
}

func gcm(ke []byte) (cipher.AEAD, error) {
	block, err := aes.NewCipher(ke)
	if err != nil {
		return nil, err
	}
	return cipher.NewGCM(block)
}

// W derives the password scalar from the pairing code with a memory-hard
// function (RFC 9382 §3.2 recommends an MHF): Argon2id over the code, salted
// with the pairing context so the same code yields different w per server /
// pairing session. 64 output bytes reduced mod n keep the bias negligible.
func W(code string, serverID, nameplate string) *big.Int {
	salt := sha256.Sum256([]byte("copysync-spake2|" + serverID + "|" + nameplate))
	raw := argon2.IDKey([]byte(code), salt[:], 1, 64*1024, 4, 64)
	w := new(big.Int).SetBytes(raw)
	w.Mod(w, order)
	if w.Sign() == 0 {
		w.SetInt64(1)
	}
	return w
}

// WFromBytes reduces a raw 32-byte scalar mod n (vectors / interop tests).
func WFromBytes(b []byte) *big.Int {
	w := new(big.Int).SetBytes(b)
	return w.Mod(w, order)
}
