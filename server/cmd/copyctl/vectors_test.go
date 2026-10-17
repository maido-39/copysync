package main

// Cross-implementation protocol vectors. The SAME file (testdata/
// protocol-vectors.json at the repo root) is checked by this Go test, by the
// Rust core (clients/desktop/core/tests/vectors.rs) and by the Android unit
// test (clients/android/app/src/test/.../ProtocolVectorsTest.kt), so a drift in
// any port of the wire format, the E2E KDF/AEAD, or the privacy classifier
// fails a test instead of surfacing as "Android can't decrypt desktop clips".
//
// Regenerate the E2E section (the sealed sample uses a random nonce) with:
//   COPYSYNC_WRITE_VECTORS=1 go test ./cmd/copyctl -run TestProtocolVectors

import (
	"bytes"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"os"
	"path/filepath"
	"testing"

	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/privacy"
	"github.com/syaro/copysync/internal/protocol"
	"github.com/syaro/copysync/internal/spake2"
)

const vectorsPath = "../../../testdata/protocol-vectors.json"

type vectors struct {
	E2E struct {
		Passphrase string `json:"passphrase"`
		ServerID   string `json:"serverId"`
		KeyHex     string `json:"keyHex"`
		KeyID      string `json:"keyId"`
		Samples    []struct {
			Plaintext string `json:"plaintext"`
			RawB64    string `json:"rawB64"` // nonce(12) || ciphertext || tag(16), standard base64
		} `json:"samples"`
		// Chunked AEAD (enc.alg = aes-256-gcm-chunked), deterministic: the
		// generator fixes the nonce prefix and uses tiny chunks so the vectors
		// cover a multi-chunk stream, an exact chunk-boundary end, and an empty
		// plaintext. Same key as above.
		Chunked []chunkedVec `json:"chunked"`
	} `json:"e2e"`
	// SPAKE2 pairing (RFC 9382, P-256): the password scalar derivation W() and
	// one full exchange with fixed ephemeral scalars, so the Rust and Kotlin
	// ports produce the same pA/pB/Ke/confirmations byte for byte.
	Spake2 struct {
		Code      string `json:"code"`
		ServerID  string `json:"serverId"`
		Nameplate string `json:"nameplate"`
		WHex      string `json:"wHex"`
		IdA       string `json:"idA"`
		IdB       string `json:"idB"`
		XHex      string `json:"xHex"`
		YHex      string `json:"yHex"`
		PAHex     string `json:"pAHex"`
		PBHex     string `json:"pBHex"`
		KeHex     string `json:"keHex"`
		ConfAHex  string `json:"confAHex"`
		ConfBHex  string `json:"confBHex"`
	} `json:"spake2"`
	Privacy struct {
		CustomPatterns []string `json:"customPatterns"`
		Cases          []struct {
			Text  string  `json:"text"`
			Label *string `json:"label"` // null = not sensitive
		} `json:"cases"`
	} `json:"privacy"`
	Frames []struct {
		Name   string          `json:"name"`
		Frame  string          `json:"frame"`
		Type   string          `json:"type"`
		Expect json.RawMessage `json:"expect"`
	} `json:"frames"`
}

type chunkedVec struct {
	Name          string `json:"name"`
	PrefixHex     string `json:"prefixHex"`
	ChunkSize     uint32 `json:"chunkSize"`
	PlaintextHex  string `json:"plaintextHex"`
	CiphertextHex string `json:"ciphertextHex"`
}

func str(s string) *string { return &s }

// seed is the hand-written part of the vector file; the generator fills in the
// derived E2E material and asserts the privacy expectations against this port.
func seed() vectors {
	var v vectors
	v.E2E.Passphrase = "secret-pass-한글"
	v.E2E.ServerID = "srv_vec_0001"
	v.E2E.Samples = append(v.E2E.Samples, struct {
		Plaintext string `json:"plaintext"`
		RawB64    string `json:"rawB64"`
	}{Plaintext: "hello 한글 ✓ vectors"})
	pat := bytes.Repeat([]byte("0123456789"), 10) // 100 bytes
	v.E2E.Chunked = []chunkedVec{
		{Name: "multi-chunk-100B-c32", PrefixHex: "0001020304050607", ChunkSize: 32, PlaintextHex: hex.EncodeToString(pat)},
		{Name: "exact-boundary-64B-c32", PrefixHex: "a0a1a2a3a4a5a6a7", ChunkSize: 32, PlaintextHex: hex.EncodeToString(pat[:64])},
		{Name: "empty-c32", PrefixHex: "ffffffffffffffff", ChunkSize: 32, PlaintextHex: ""},
		{Name: "small-default-chunk", PrefixHex: "1122334455667788", ChunkSize: chunkSize, PlaintextHex: hex.EncodeToString([]byte("hello"))},
	}
	v.Spake2.Code, v.Spake2.ServerID, v.Spake2.Nameplate = "12345678", "srv_vec_0001", "042"
	v.Spake2.IdA, v.Spake2.IdB = "vec-device", "srv_vec_0001"
	v.Spake2.XHex = "1111111111111111111111111111111111111111111111111111111111111111"
	v.Spake2.YHex = "2222222222222222222222222222222222222222222222222222222222222222"
	v.Privacy.CustomPatterns = []string{`^sk-[A-Za-z0-9]{20,}$`}
	for _, c := range []struct {
		t string
		l *string
	}{
		{"-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----", str("private key")},
		{"otpauth://totp/Example:alice@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Example", str("OTP secret")},
		{"4111 1111 1111 1111", str("payment card")},
		{"Xk9#mP2$vL8@qR4!", str("password-like")},
		{"sk-abcdefghijklmnopqrstuvwxyz1234", str("custom pattern")},
		{"https://example.com/some/path?x=1&y=2", nil},
		{"alice@example.com", nil},
		{"/usr/local/bin/copysync", nil},
		{"The quick brown fox jumps over the lazy dog", nil},
		{"hello", nil},
		{"안녕하세요 오늘 회의는 3시입니다", nil},
		{"", nil},
	} {
		v.Privacy.Cases = append(v.Privacy.Cases, struct {
			Text  string  `json:"text"`
			Label *string `json:"label"`
		}{c.t, c.l})
	}
	clipAll := `{"t":"clip","d":{"id":"c1","originDeviceId":"dev_a","seq":7,"ts":"2026-09-11T12:00:00Z","mime":["text/plain"],"inlineText":"hi","size":2,"sha256":"8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4","targets":"all"}}`
	clipTargets := `{"t":"clip","d":{"id":"c2","originDeviceId":"dev_a","seq":8,"ts":"2026-09-11T12:00:01Z","mime":["image/png"],"blobId":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","name":"shot.png","onDemand":true,"size":1234,"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","targets":["dev_b","dev_c"],"enc":{"alg":"aes-256-gcm","keyId":"00112233aabbccdd","nonce":""}}}`
	helloOk := `{"t":"hello_ok","d":{"serverId":"srv_vec_0001","serverName":"Vec","e2e":true,"you":{"id":"dev_a","name":"A","platform":"linux","pool":""},"roster":[],"maxMsg":65536,"blobCap":104857600,"onDemandThreshold":5242880,"pools":["default","work"],"pool":"default"}}`
	ack := `{"t":"ack","d":{"id":"c1","status":"rejected","message":"e2e_required"}}`
	add := func(name, frame, typ, expect string) {
		v.Frames = append(v.Frames, struct {
			Name   string          `json:"name"`
			Frame  string          `json:"frame"`
			Type   string          `json:"type"`
			Expect json.RawMessage `json:"expect"`
		}{name, frame, typ, json.RawMessage(expect)})
	}
	add("clip-all", clipAll, "clip", `{"id":"c1","originDeviceId":"dev_a","seq":7,"inlineText":"hi","targetsAll":true}`)
	add("clip-targets-blob", clipTargets, "clip", `{"id":"c2","blobId":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","onDemand":true,"targets":["dev_b","dev_c"],"encKeyId":"00112233aabbccdd"}`)
	add("hello-ok", helloOk, "hello_ok", `{"serverId":"srv_vec_0001","e2e":true,"maxMsg":65536,"onDemandThreshold":5242880,"pool":"default","pools":["default","work"]}`)
	add("ack-rejected", ack, "ack", `{"id":"c1","status":"rejected","message":"e2e_required"}`)
	return v
}

func TestProtocolVectors(t *testing.T) {
	var v vectors
	if os.Getenv("COPYSYNC_WRITE_VECTORS") == "1" {
		v = seed()
		key := deriveKey(v.E2E.Passphrase, v.E2E.ServerID)
		v.E2E.KeyHex = hex.EncodeToString(key)
		v.E2E.KeyID = keyID(key)
		for i := range v.E2E.Samples {
			raw, err := seal(key, []byte(v.E2E.Samples[i].Plaintext))
			if err != nil {
				t.Fatal(err)
			}
			v.E2E.Samples[i].RawB64 = base64.StdEncoding.EncodeToString(raw)
		}
		{
			sp := &v.Spake2
			w := spake2.W(sp.Code, sp.ServerID, sp.Nameplate)
			sp.WHex = fmt.Sprintf("%064x", w)
			a := spake2.StartScalar(spake2.RoleA, []byte(sp.IdA), []byte(sp.IdB), w, new(big.Int).SetBytes(mustHex(t, sp.XHex)))
			b := spake2.StartScalar(spake2.RoleB, []byte(sp.IdA), []byte(sp.IdB), w, new(big.Int).SetBytes(mustHex(t, sp.YHex)))
			ka, err := a.Finish(b.Msg())
			if err != nil {
				t.Fatal(err)
			}
			sp.PAHex, sp.PBHex = hex.EncodeToString(a.Msg()), hex.EncodeToString(b.Msg())
			sp.KeHex, sp.ConfAHex, sp.ConfBHex = hex.EncodeToString(ka.Ke), hex.EncodeToString(ka.ConfA), hex.EncodeToString(ka.ConfB)
		}
		for i := range v.E2E.Chunked {
			cv := &v.E2E.Chunked[i]
			var prefix [8]byte
			copy(prefix[:], mustHex(t, cv.PrefixHex))
			var out bytes.Buffer
			if err := sealStreamWith(key, prefix, cv.ChunkSize, bytes.NewReader(mustHex(t, cv.PlaintextHex)), &out); err != nil {
				t.Fatal(err)
			}
			cv.CiphertextHex = hex.EncodeToString(out.Bytes())
		}
		b, _ := json.MarshalIndent(v, "", "  ")
		if err := os.MkdirAll(filepath.Dir(vectorsPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(vectorsPath, append(b, '\n'), 0o644); err != nil {
			t.Fatal(err)
		}
		t.Logf("wrote %s", vectorsPath)
	}
	data, err := os.ReadFile(vectorsPath)
	if err != nil {
		t.Skipf("vectors file missing (%v); generate with COPYSYNC_WRITE_VECTORS=1", err)
	}
	if err := json.Unmarshal(data, &v); err != nil {
		t.Fatal(err)
	}

	// E2E: KDF + fingerprint + AEAD open must agree byte-for-byte across ports.
	key := deriveKey(v.E2E.Passphrase, v.E2E.ServerID)
	if got := hex.EncodeToString(key); got != v.E2E.KeyHex {
		t.Fatalf("deriveKey = %s, vectors %s", got, v.E2E.KeyHex)
	}
	if got := keyID(key); got != v.E2E.KeyID {
		t.Fatalf("keyID = %s, vectors %s", got, v.E2E.KeyID)
	}
	for _, s := range v.E2E.Samples {
		raw, err := base64.StdEncoding.DecodeString(s.RawB64)
		if err != nil {
			t.Fatal(err)
		}
		pt, err := open(key, raw)
		if err != nil || string(pt) != s.Plaintext {
			t.Fatalf("open = %q/%v, want %q", pt, err, s.Plaintext)
		}
		// round trip through this port's seal as well
		raw2, _ := seal(key, []byte(s.Plaintext))
		if pt2, err := open(key, raw2); err != nil || string(pt2) != s.Plaintext {
			t.Fatalf("seal/open round trip failed: %v", err)
		}
	}

	// SPAKE2: W derivation + a fixed-scalar exchange must match byte for byte.
	{
		sp := v.Spake2
		w := spake2.W(sp.Code, sp.ServerID, sp.Nameplate)
		if got := fmt.Sprintf("%064x", w); got != sp.WHex {
			t.Fatalf("spake2.W = %s, vectors %s", got, sp.WHex)
		}
		a := spake2.StartScalar(spake2.RoleA, []byte(sp.IdA), []byte(sp.IdB), w, new(big.Int).SetBytes(mustHex(t, sp.XHex)))
		b := spake2.StartScalar(spake2.RoleB, []byte(sp.IdA), []byte(sp.IdB), w, new(big.Int).SetBytes(mustHex(t, sp.YHex)))
		if hex.EncodeToString(a.Msg()) != sp.PAHex || hex.EncodeToString(b.Msg()) != sp.PBHex {
			t.Fatalf("spake2 messages drifted")
		}
		ka, _ := a.Finish(b.Msg())
		kb, _ := b.Finish(a.Msg())
		if hex.EncodeToString(ka.Ke) != sp.KeHex || hex.EncodeToString(ka.ConfA) != sp.ConfAHex || hex.EncodeToString(kb.ConfB) != sp.ConfBHex {
			t.Fatalf("spake2 key schedule drifted")
		}
	}

	// Chunked AEAD: byte-exact seal with a fixed prefix, open, and tamper checks.
	for _, cv := range v.E2E.Chunked {
		pt := mustHex(t, cv.PlaintextHex)
		ct := mustHex(t, cv.CiphertextHex)
		var prefix [8]byte
		copy(prefix[:], mustHex(t, cv.PrefixHex))
		var out bytes.Buffer
		if err := sealStreamWith(key, prefix, cv.ChunkSize, bytes.NewReader(pt), &out); err != nil {
			t.Fatalf("%s: sealStreamWith: %v", cv.Name, err)
		}
		if !bytes.Equal(out.Bytes(), ct) {
			t.Fatalf("%s: chunked ciphertext drifted:\n got %x\nwant %x", cv.Name, out.Bytes(), ct)
		}
		var dec bytes.Buffer
		if n, err := openStream(key, bytes.NewReader(ct), &dec); err != nil || n != int64(len(pt)) || !bytes.Equal(dec.Bytes(), pt) {
			t.Fatalf("%s: openStream = %d bytes, err %v", cv.Name, n, err)
		}
		if got, err := openAny(key, e2eAlgChunked, ct); err != nil || !bytes.Equal(got, pt) {
			t.Fatalf("%s: openAny: %v", cv.Name, err)
		}
		if got, err := openAuto(key, ct); err != nil || !bytes.Equal(got, pt) {
			t.Fatalf("%s: openAuto: %v", cv.Name, err)
		}
		// Truncation (drop the last byte) and a dropped final chunk must fail.
		if _, err := openStream(key, bytes.NewReader(ct[:len(ct)-1]), io.Discard); err == nil {
			t.Fatalf("%s: truncated ciphertext accepted", cv.Name)
		}
		if int(cv.ChunkSize) < len(pt) {
			cut := ct[:len(ct)-(len(pt)%int(cv.ChunkSize))-gcmTag]
			if len(pt)%int(cv.ChunkSize) == 0 {
				cut = ct[:len(ct)-int(cv.ChunkSize)-gcmTag]
			}
			if _, err := openStream(key, bytes.NewReader(cut), io.Discard); err == nil {
				t.Fatalf("%s: ciphertext missing its final chunk accepted", cv.Name)
			}
		}
		// A random-prefix seal round-trips too.
		var rt bytes.Buffer
		if err := sealStream(key, bytes.NewReader(pt), &rt); err != nil {
			t.Fatal(err)
		}
		if got, err := openAny(key, e2eAlgChunked, rt.Bytes()); err != nil || !bytes.Equal(got, pt) {
			t.Fatalf("%s: random-prefix round trip: %v", cv.Name, err)
		}
	}

	// Privacy classifier parity.
	custom, errs := privacy.CompilePatterns(v.Privacy.CustomPatterns)
	if len(errs) > 0 {
		t.Fatal(errs)
	}
	for _, c := range v.Privacy.Cases {
		got := privacy.Classify(c.Text, custom)
		switch {
		case c.Label == nil && got != 0:
			t.Errorf("Classify(%q) = %s, want not sensitive", c.Text, got.Label())
		case c.Label != nil && (got == 0 || got.Label() != *c.Label):
			t.Errorf("Classify(%q) = %v, want %s", c.Text, got, *c.Label)
		}
	}

	// Wire frames: field names + union encodings.
	for _, f := range v.Frames {
		env, err := protocol.DecodeEnvelope([]byte(f.Frame))
		if err != nil || env.T != f.Type {
			t.Fatalf("%s: envelope type %q err %v", f.Name, env.T, err)
		}
		var exp map[string]any
		_ = json.Unmarshal(f.Expect, &exp)
		switch f.Type {
		case "clip":
			var ev model.ClipEvent
			if err := env.Decode(&ev); err != nil {
				t.Fatalf("%s: %v", f.Name, err)
			}
			if ev.ID != exp["id"] {
				t.Errorf("%s: id %q", f.Name, ev.ID)
			}
			if o, ok := exp["originDeviceId"]; ok && string(ev.OriginDevice) != o {
				t.Errorf("%s: origin %q", f.Name, ev.OriginDevice)
			}
			if s, ok := exp["seq"]; ok && float64(ev.Seq) != s {
				t.Errorf("%s: seq %d", f.Name, ev.Seq)
			}
			if s, ok := exp["inlineText"]; ok && ev.InlineText != s {
				t.Errorf("%s: inlineText %q", f.Name, ev.InlineText)
			}
			if a, ok := exp["targetsAll"]; ok && ev.Targets.All != a {
				t.Errorf("%s: targets.all %v", f.Name, ev.Targets.All)
			}
			if ids, ok := exp["targets"].([]any); ok {
				if len(ev.Targets.Devices) != len(ids) || ev.Targets.All {
					t.Errorf("%s: targets %v", f.Name, ev.Targets)
				}
			}
			if b, ok := exp["blobId"]; ok && string(ev.BlobID) != b {
				t.Errorf("%s: blobId %q", f.Name, ev.BlobID)
			}
			if od, ok := exp["onDemand"]; ok && ev.OnDemand != od {
				t.Errorf("%s: onDemand %v", f.Name, ev.OnDemand)
			}
			if k, ok := exp["encKeyId"]; ok && (ev.Enc == nil || ev.Enc.KeyID != k) {
				t.Errorf("%s: enc.keyId %v", f.Name, ev.Enc)
			}
			// Re-encoding keeps the camelCase names + the targets union.
			again, _ := json.Marshal(ev)
			for _, must := range []string{`"originDeviceId"`, `"inlineText"`, `"sha256"`, `"targets"`} {
				if !containsBytes(again, must) && (must != `"inlineText"` || ev.InlineText != "") {
					t.Errorf("%s: re-encoded frame lacks %s: %s", f.Name, must, again)
				}
			}
		case "hello_ok":
			var ok protocol.HelloOK
			if err := env.Decode(&ok); err != nil {
				t.Fatalf("%s: %v", f.Name, err)
			}
			if ok.ServerID != exp["serverId"] || ok.E2E != exp["e2e"] || float64(ok.MaxMsg) != exp["maxMsg"] ||
				float64(ok.OnDemandThreshold) != exp["onDemandThreshold"] || ok.Pool != exp["pool"] || len(ok.Pools) != 2 {
				t.Errorf("%s: decoded %+v", f.Name, ok)
			}
		case "ack":
			var a protocol.Ack
			if err := env.Decode(&a); err != nil {
				t.Fatalf("%s: %v", f.Name, err)
			}
			if a.ID != exp["id"] || a.Status != exp["status"] || a.Message != exp["message"] {
				t.Errorf("%s: decoded %+v", f.Name, a)
			}
		}
	}
}

func mustHex(t *testing.T, s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

func containsBytes(b []byte, s string) bool {
	return json.Valid(b) && len(b) > 0 && (string(b) != "" && indexOf(string(b), s) >= 0)
}

func indexOf(h, n string) int {
	for i := 0; i+len(n) <= len(h); i++ {
		if h[i:i+len(n)] == n {
			return i
		}
	}
	return -1
}
