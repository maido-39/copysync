package main

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/coder/websocket"
	"github.com/syaro/copysync/internal/model"
	"github.com/syaro/copysync/internal/protocol"
	"github.com/syaro/copysync/internal/spake2"
)

// pinnedTLS builds a tls.Config that accepts exactly the certificate whose
// SubjectPublicKeyInfo SHA-256 matches pinB64 (the SPKI pin), and nothing else.
func pinnedTLS(pinB64 string) (*tls.Config, error) {
	pin, err := base64.StdEncoding.DecodeString(pinB64)
	if err != nil || len(pin) != sha256.Size {
		return nil, errors.New("invalid SPKI pin")
	}
	return &tls.Config{
		// We deliberately replace the default verification with our own SPKI
		// check below — trust is anchored on the pin, not on a CA.
		InsecureSkipVerify: true,
		VerifyPeerCertificate: func(rawCerts [][]byte, _ [][]*x509.Certificate) error {
			if len(rawCerts) == 0 {
				return errors.New("server presented no certificate")
			}
			cert, err := x509.ParseCertificate(rawCerts[0])
			if err != nil {
				return err
			}
			sum := sha256.Sum256(cert.RawSubjectPublicKeyInfo)
			if !hmac.Equal(sum[:], pin) {
				return errors.New("server SPKI pin mismatch (possible MITM)")
			}
			return nil
		},
	}, nil
}

func pinnedHTTPClient(pinB64 string) (*http.Client, error) {
	tc, err := pinnedTLS(pinB64)
	if err != nil {
		return nil, err
	}
	return &http.Client{Timeout: 60 * time.Second, Transport: &http.Transport{TLSClientConfig: tc}}, nil
}

type serverInfo struct {
	ServerID   string `json:"serverId"`
	ServerName string `json:"serverName"`
	SPKIPin    string `json:"spkiPin"`
	Proto      int    `json:"proto"`
}

// fetchServerInfoInsecure reads /pair/serverinfo WITHOUT pinning, for
// trust-on-first-use discovery of the pin. Only used at pairing time.
func fetchServerInfoInsecure(serverURL string) (serverInfo, error) {
	c := &http.Client{Timeout: 15 * time.Second, Transport: &http.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}}
	var si serverInfo
	resp, err := c.Get(strings.TrimRight(serverURL, "/") + "/pair/serverinfo")
	if err != nil {
		return si, err
	}
	defer resp.Body.Close()
	return si, json.NewDecoder(resp.Body).Decode(&si)
}

// spakePairing pairs WITHOUT a pin: the pairing code is the SPAKE2 password
// (RFC 9382), so the server proves it knows the code before the device accepts
// its SPKI pin, and the device token comes back sealed under the shared key. An
// on-path attacker on this unpinned connection learns nothing and cannot pass.
// code is "<nameplate>-<secret>" as shown by the admin UI / QR.
func spakePairing(serverURL, code, name string) (Config, error) {
	nameplate, _, ok := strings.Cut(code, "-")
	if !ok || nameplate == "" {
		return Config{}, fmt.Errorf("pairing code %q has no nameplate (expected NNN-XXXXXXXX); pass --pin to use the pinned claim", code)
	}
	c := &http.Client{Timeout: 20 * time.Second, Transport: &http.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}} // unauthenticated on purpose: SPAKE2 authenticates
	base := strings.TrimRight(serverURL, "/")
	// We need the server id for the transcript identities; it is public.
	si, err := fetchServerInfoInsecure(serverURL)
	if err != nil {
		return Config{}, fmt.Errorf("could not fetch server info: %w", err)
	}
	st, err := spake2.Start(spake2.RoleA, []byte(name), []byte(si.ServerID), spake2.W(code[len(nameplate)+1:], si.ServerID, nameplate))
	if err != nil {
		return Config{}, err
	}
	body, _ := json.Marshal(map[string]string{"nameplate": nameplate, "deviceName": name, "pA": base64.StdEncoding.EncodeToString(st.Msg())})
	resp, err := c.Post(base+"/pair/spake2/start", "application/json", bytes.NewReader(body))
	if err != nil {
		return Config{}, err
	}
	data, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return Config{}, fmt.Errorf("pair failed (HTTP %d): %s", resp.StatusCode, strings.TrimSpace(string(data)))
	}
	var startRaw struct {
		SID      string `json:"sid"`
		ServerID string `json:"serverId"`
		PB       string `json:"pB"`
		ConfB    string `json:"confB"`
	}
	if err := json.Unmarshal(data, &startRaw); err != nil {
		return Config{}, err
	}
	pB, err1 := base64.StdEncoding.DecodeString(startRaw.PB)
	confB, err2 := base64.StdEncoding.DecodeString(startRaw.ConfB)
	if err1 != nil || err2 != nil || startRaw.ServerID != si.ServerID {
		return Config{}, fmt.Errorf("pair failed: malformed SPAKE2 response")
	}
	keys, err := st.Finish(pB)
	if err != nil {
		return Config{}, fmt.Errorf("pair failed: %w", err)
	}
	if err := keys.Verify(spake2.RoleA, confB); err != nil {
		return Config{}, fmt.Errorf("pair failed: the server could not prove it knows this pairing code (wrong code, or someone in the middle)")
	}
	body, _ = json.Marshal(map[string]string{"sid": startRaw.SID, "confA": base64.StdEncoding.EncodeToString(keys.ConfA), "platform": "linux"})
	resp, err = c.Post(base+"/pair/spake2/finish", "application/json", bytes.NewReader(body))
	if err != nil {
		return Config{}, err
	}
	data, _ = io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return Config{}, fmt.Errorf("pair failed (HTTP %d): %s", resp.StatusCode, strings.TrimSpace(string(data)))
	}
	var fin struct {
		Sealed string `json:"sealed"`
	}
	if err := json.Unmarshal(data, &fin); err != nil {
		return Config{}, err
	}
	sealed, err := base64.StdEncoding.DecodeString(fin.Sealed)
	if err != nil {
		return Config{}, err
	}
	plain, err := spake2.OpenResult(keys.Ke, []byte(startRaw.SID), sealed)
	if err != nil {
		return Config{}, fmt.Errorf("pair failed: sealed result does not verify (tampered?)")
	}
	var r struct {
		DeviceID   string `json:"deviceId"`
		Token      string `json:"token"`
		ServerID   string `json:"serverId"`
		ServerName string `json:"serverName"`
		SPKIPin    string `json:"spkiPin"`
	}
	if err := json.Unmarshal(plain, &r); err != nil {
		return Config{}, err
	}
	if r.SPKIPin == "" {
		return Config{}, fmt.Errorf("pair failed: server returned no pin")
	}
	return Config{ServerURL: serverURL, ServerName: r.ServerName, ServerID: r.ServerID, DeviceID: r.DeviceID, DeviceName: name, Token: r.Token, Pin: r.SPKIPin}, nil
}

// claimPairing redeems an OTP over the pinned connection and returns a Config.
func claimPairing(httpc *http.Client, serverURL, otp, name string) (Config, error) {
	body, _ := json.Marshal(map[string]string{"otp": otp, "deviceName": name, "platform": "linux"})
	resp, err := httpc.Post(strings.TrimRight(serverURL, "/")+"/pair/claim", "application/json", bytes.NewReader(body))
	if err != nil {
		return Config{}, err
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != http.StatusOK {
		return Config{}, fmt.Errorf("pair failed (HTTP %d): %s", resp.StatusCode, strings.TrimSpace(string(data)))
	}
	var r struct {
		DeviceID   string `json:"deviceId"`
		Token      string `json:"token"`
		ServerID   string `json:"serverId"`
		ServerName string `json:"serverName"`
	}
	if err := json.Unmarshal(data, &r); err != nil {
		return Config{}, err
	}
	return Config{ServerURL: serverURL, ServerName: r.ServerName, ServerID: r.ServerID, DeviceID: r.DeviceID, DeviceName: name, Token: r.Token}, nil
}

// Client is a paired copyctl device.
type Client struct {
	cfg   Config
	httpc *http.Client
	echo  *echoGuard
	hist  *History

	mu     sync.Mutex
	seq    uint64
	served map[model.BlobID]string // on-demand blobs this client holds: id -> file path

	key []byte // E2E group key (nil = E2E off)
	kid string // key fingerprint
}

func newClient(cfg Config, hist *History) (*Client, error) {
	hc, err := pinnedHTTPClient(cfg.Pin)
	if err != nil {
		return nil, err
	}
	c := &Client{cfg: cfg, httpc: hc, echo: newEchoGuard(), hist: hist, served: make(map[model.BlobID]string)}
	if cfg.E2EPass != "" && cfg.ServerID != "" {
		c.key = deriveKey(cfg.E2EPass, cfg.ServerID)
		c.kid = keyID(c.key)
	}
	return c, nil
}

// decryptText returns the plaintext of an encrypted clip, or ok=false.
func (c *Client) decryptText(ev model.ClipEvent) (string, bool) {
	if c.key == nil || (ev.Enc.KeyID != "" && ev.Enc.KeyID != c.kid) {
		return "", false
	}
	raw, err := base64.StdEncoding.DecodeString(ev.InlineText)
	if err != nil {
		return "", false
	}
	pt, err := open(c.key, raw)
	return string(pt), err == nil
}

func (c *Client) decryptBytes(ev model.ClipEvent, data []byte) ([]byte, bool) {
	if c.key == nil || (ev.Enc.KeyID != "" && ev.Enc.KeyID != c.kid) {
		return nil, false
	}
	pt, err := openAny(c.key, ev.Enc.Alg, data)
	return pt, err == nil
}

func (c *Client) e2eWhy(ev model.ClipEvent) string {
	if c.key == nil {
		return "no passphrase"
	}
	if ev.Enc != nil && ev.Enc.KeyID != "" && ev.Enc.KeyID != c.kid {
		return "key mismatch"
	}
	return "cannot decrypt"
}

func (c *Client) wsURL() string {
	u := strings.TrimRight(c.cfg.ServerURL, "/")
	u = strings.Replace(u, "https://", "wss://", 1)
	u = strings.Replace(u, "http://", "ws://", 1)
	return u + "/ws"
}

func (c *Client) connect(ctx context.Context) (*websocket.Conn, protocol.HelloOK, error) {
	conn, _, err := websocket.Dial(ctx, c.wsURL(), &websocket.DialOptions{HTTPClient: c.httpc})
	if err != nil {
		return nil, protocol.HelloOK{}, err
	}
	conn.SetReadLimit(16 << 20)
	hello := protocol.Hello{
		DeviceID: model.DeviceID(c.cfg.DeviceID), DeviceName: c.cfg.DeviceName,
		Token: c.cfg.Token, Platform: "linux", Proto: protocol.Proto,
	}
	if err := writeMsg(ctx, conn, protocol.TypeHello, hello); err != nil {
		_ = conn.CloseNow()
		return nil, protocol.HelloOK{}, err
	}
	env, err := readMsg(ctx, conn)
	if err != nil {
		_ = conn.CloseNow()
		return nil, protocol.HelloOK{}, err
	}
	switch env.T {
	case protocol.TypeHelloOK:
		var ok protocol.HelloOK
		_ = env.Decode(&ok)
		return conn, ok, nil
	case protocol.TypeHelloErr:
		var he protocol.HelloErr
		_ = env.Decode(&he)
		_ = conn.CloseNow()
		return nil, protocol.HelloOK{}, fmt.Errorf("server rejected connection: %s (%s)", he.Message, he.Code)
	default:
		_ = conn.CloseNow()
		return nil, protocol.HelloOK{}, fmt.Errorf("unexpected first frame %q", env.T)
	}
}

func (c *Client) nextSeq() uint64 {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.seq++
	return c.seq
}

func (c *Client) sendText(ctx context.Context, conn *websocket.Conn, text string, targets model.Targets) (string, error) {
	ev := model.ClipEvent{
		ID: newID(), Seq: c.nextSeq(), TS: time.Now().Format(time.RFC3339), Mime: []string{"text/plain"},
		InlineText: text, Size: int64(len(text)), Targets: targets,
	}
	if c.key != nil {
		raw, err := seal(c.key, []byte(text))
		if err != nil {
			return "", err
		}
		ev.InlineText = base64.StdEncoding.EncodeToString(raw)
		sum := sha256.Sum256(raw)
		ev.Sha256 = hex.EncodeToString(sum[:])
		ev.Enc = &model.EncMeta{Alg: e2eAlg, KeyID: c.kid}
	} else {
		sum := sha256.Sum256([]byte(text))
		ev.Sha256 = hex.EncodeToString(sum[:])
	}
	return ev.ID, writeMsg(ctx, conn, protocol.TypeClip, ev)
}

// uploadedBlob is an eager blob that has been PUT to the server and is ready to
// be advertised with a clip frame.
type uploadedBlob struct {
	id   model.BlobID
	sha  string // sha256 of the uploaded payload (ciphertext when E2E)
	size int64  // plaintext size
	enc  *model.EncMeta
}

// uploadBlob seals (E2E) and PUTs content over HTTP. It needs no control
// channel, so callers can do it BEFORE connecting the WebSocket: this single-
// goroutine client does not read the socket while a PUT is in flight, and a PUT
// that outlasts the server's ping window (a stalled disk made a 50 KB PUT take
// 50 s) got the connection reaped by the idle watchdog and the clip lost.
func (c *Client) uploadBlob(content []byte) (uploadedBlob, error) {
	payload := content
	var enc *model.EncMeta
	if c.key != nil {
		alg := algFor(int64(len(content)))
		var raw []byte
		if alg == e2eAlgChunked {
			var buf bytes.Buffer
			if err := sealStream(c.key, bytes.NewReader(content), &buf); err != nil {
				return uploadedBlob{}, err
			}
			raw = buf.Bytes()
		} else {
			var err error
			if raw, err = seal(c.key, content); err != nil {
				return uploadedBlob{}, err
			}
		}
		payload = raw
		enc = &model.EncMeta{Alg: alg, KeyID: c.kid}
	}
	bid, err := c.putBlob(payload)
	if err != nil {
		return uploadedBlob{}, err
	}
	sum := sha256.Sum256(payload)
	return uploadedBlob{id: bid, sha: hex.EncodeToString(sum[:]), size: int64(len(content)), enc: enc}, nil
}

// advertiseBlob sends the clip frame for an already-uploaded blob; returns the clip id.
func (c *Client) advertiseBlob(ctx context.Context, conn *websocket.Conn, b uploadedBlob, mimeType, name string, targets model.Targets) (string, error) {
	if mimeType == "" {
		mimeType = "application/octet-stream"
	}
	ev := model.ClipEvent{
		ID: newID(), Seq: c.nextSeq(), TS: time.Now().Format(time.RFC3339), Mime: []string{mimeType},
		Name: name, BlobID: b.id, Size: b.size, Sha256: b.sha, Enc: b.enc, Targets: targets,
	}
	return ev.ID, writeMsg(ctx, conn, protocol.TypeClip, ev)
}

func (c *Client) sendBlob(ctx context.Context, conn *websocket.Conn, content []byte, mimeType, name string, targets model.Targets) (string, error) {
	b, err := c.uploadBlob(content)
	if err != nil {
		return "", err
	}
	return c.advertiseBlob(ctx, conn, b, mimeType, name, targets)
}

func (c *Client) putBlob(content []byte) (model.BlobID, error) {
	sum := sha256.Sum256(content)
	id := "sha256:" + hex.EncodeToString(sum[:])
	req, _ := http.NewRequest(http.MethodPut, strings.TrimRight(c.cfg.ServerURL, "/")+"/blob/"+id, bytes.NewReader(content))
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	req.ContentLength = int64(len(content))
	resp, err := c.httpc.Do(req)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusCreated && resp.StatusCode != http.StatusOK {
		b, _ := io.ReadAll(resp.Body)
		return "", fmt.Errorf("blob PUT %d: %s", resp.StatusCode, strings.TrimSpace(string(b)))
	}
	return model.BlobID(id), nil
}

// putBlobFile streams a file whose content address is already known (the
// sha256 of exactly its bytes) — on-demand serving and large E2E uploads no
// longer read the whole file into memory first.
func (c *Client) putBlobFile(path string, id model.BlobID) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil {
		return err
	}
	req, _ := http.NewRequest(http.MethodPut, strings.TrimRight(c.cfg.ServerURL, "/")+"/blob/"+string(id), f)
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	req.ContentLength = st.Size()
	resp, err := c.httpc.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusCreated && resp.StatusCode != http.StatusOK {
		b, _ := io.ReadAll(resp.Body)
		return fmt.Errorf("blob PUT %d: %s", resp.StatusCode, strings.TrimSpace(string(b)))
	}
	return nil
}

func (c *Client) getBlob(id model.BlobID) ([]byte, error) {
	req, _ := http.NewRequest(http.MethodGet, strings.TrimRight(c.cfg.ServerURL, "/")+"/blob/"+string(id), nil)
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	resp, err := c.httpc.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("blob GET %d", resp.StatusCode)
	}
	return io.ReadAll(resp.Body)
}

func (c *Client) waitAck(ctx context.Context, conn *websocket.Conn, id string) (protocol.Ack, error) {
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		env, err := readMsg(ctx, conn)
		if err != nil {
			return protocol.Ack{}, err
		}
		if env.T == protocol.TypeAck {
			var a protocol.Ack
			_ = env.Decode(&a)
			if a.ID == id {
				return a, nil
			}
		}
	}
	return protocol.Ack{}, errors.New("timed out waiting for ack")
}

func writeMsg(ctx context.Context, conn *websocket.Conn, t string, payload any) error {
	b, err := protocol.Encode(t, payload)
	if err != nil {
		return err
	}
	return conn.Write(ctx, websocket.MessageText, b)
}

func readMsg(ctx context.Context, conn *websocket.Conn) (protocol.Envelope, error) {
	_, data, err := conn.Read(ctx)
	if err != nil {
		return protocol.Envelope{}, err
	}
	return protocol.DecodeEnvelope(data)
}

func newID() string {
	var b [16]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func parseTargets(s string) model.Targets {
	s = strings.TrimSpace(s)
	if s == "" || s == "all" {
		return model.Targets{All: true}
	}
	var ids []model.DeviceID
	for _, p := range strings.Split(s, ",") {
		if p = strings.TrimSpace(p); p != "" {
			ids = append(ids, model.DeviceID(p))
		}
	}
	return model.Targets{Devices: ids}
}

// echoGuard records the hashes of clips we just wrote to the OS clipboard so we
// don't rebroadcast them when the clipboard-change event fires.
type echoGuard struct {
	mu     sync.Mutex
	seenAt map[string]time.Time
}

func newEchoGuard() *echoGuard { return &echoGuard{seenAt: make(map[string]time.Time)} }

func (e *echoGuard) markWritten(sha string) {
	e.mu.Lock()
	e.seenAt[sha] = time.Now()
	e.mu.Unlock()
}

func (e *echoGuard) seen(sha string) bool {
	e.mu.Lock()
	defer e.mu.Unlock()
	// Expire stale entries here (the map otherwise grew by one per received
	// clip for the life of a `run`).
	for k, at := range e.seenAt {
		if time.Since(at) >= 10*time.Second {
			delete(e.seenAt, k)
		}
	}
	t, ok := e.seenAt[sha]
	return ok && time.Since(t) < 10*time.Second
}

func (c *Client) holdFile(id model.BlobID, path string) {
	c.mu.Lock()
	c.served[id] = path
	c.mu.Unlock()
}

func (c *Client) servedPath(id model.BlobID) (string, bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	p, ok := c.served[id]
	return p, ok
}

func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func mimeOf(path string) string {
	if t := mime.TypeByExtension(filepath.Ext(path)); t != "" {
		return t
	}
	return "application/octet-stream"
}

// sendLazyClip advertises a file as on-demand (no upload) and remembers it so a
// later blob_request from the server can be served.
// lazyClip is an advertised on-demand blob: its content address and the clip
// id the server will ack.
type lazyClip struct {
	id     model.BlobID
	clipID string
}

func (c *Client) sendLazyClip(ctx context.Context, conn *websocket.Conn, path string, size int64, targets model.Targets) (lazyClip, error) {
	if c.key != nil {
		// Seal to a temp file, hashing as we go: the ciphertext (not the
		// plaintext) is what the server will pull, and a large file never has to
		// be resident in memory (chunked format above chunkedMin).
		alg := algFor(size)
		hexsum, ctPath, err := c.sealToTemp(path, alg)
		if err != nil {
			return lazyClip{}, err
		}
		bid := model.BlobID("sha256:" + hexsum)
		c.holdFile(bid, ctPath)
		ev := model.ClipEvent{
			ID: newID(), Seq: c.nextSeq(), TS: time.Now().Format(time.RFC3339),
			Mime: []string{mimeOf(path)}, Name: filepath.Base(path), BlobID: bid,
			Size: size, Sha256: hexsum, OnDemand: true, Enc: &model.EncMeta{Alg: alg, KeyID: c.kid}, Targets: targets,
		}
		return lazyClip{id: bid, clipID: ev.ID}, writeMsg(ctx, conn, protocol.TypeClip, ev)
	}
	sum, err := fileSHA256(path)
	if err != nil {
		return lazyClip{}, err
	}
	bid := model.BlobID("sha256:" + sum)
	c.holdFile(bid, path)
	ev := model.ClipEvent{
		ID: newID(), Seq: c.nextSeq(), TS: time.Now().Format(time.RFC3339),
		Mime: []string{mimeOf(path)}, Name: filepath.Base(path), BlobID: bid,
		Size: size, Sha256: sum, OnDemand: true, Targets: targets,
	}
	return lazyClip{id: bid, clipID: ev.ID}, writeMsg(ctx, conn, protocol.TypeClip, ev)
}

// sealToTemp encrypts the file at path into a 0600 temp file using alg and
// returns the ciphertext's sha256 hex plus the temp path. Streams in both
// formats; the single-shot one still needs the plaintext in memory once.
func (c *Client) sealToTemp(path, alg string) (string, string, error) {
	in, err := os.Open(path)
	if err != nil {
		return "", "", err
	}
	defer in.Close()
	tmp, err := os.CreateTemp("", "copyctl-e2e-*")
	if err != nil {
		return "", "", err
	}
	_ = tmp.Chmod(0o600)
	h := sha256.New()
	w := io.MultiWriter(tmp, h)
	if alg == e2eAlgChunked {
		err = sealStream(c.key, in, w)
	} else {
		var data, raw []byte
		if data, err = io.ReadAll(in); err == nil {
			if raw, err = seal(c.key, data); err == nil {
				_, err = w.Write(raw)
			}
		}
	}
	if cerr := tmp.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		_ = os.Remove(tmp.Name())
		return "", "", err
	}
	return hex.EncodeToString(h.Sum(nil)), tmp.Name(), nil
}

// serveLoop reads frames and answers blob_request by uploading the held file.
func (c *Client) serveLoop(ctx context.Context, conn *websocket.Conn) error {
	for {
		env, err := readMsg(ctx, conn)
		if err != nil {
			return err
		}
		if env.T != protocol.TypeBlobReq {
			continue
		}
		var br protocol.BlobRequest
		if env.Decode(&br) != nil {
			continue
		}
		path, ok := c.servedPath(model.BlobID(br.ID))
		if !ok {
			continue
		}
		// Stream the held file (the id IS its content address); a multi-GB
		// on-demand file used to be read into memory here.
		st, err := os.Stat(path)
		if err != nil {
			fmt.Fprintln(os.Stderr, "serve: stat failed:", err)
			continue
		}
		if err := c.putBlobFile(path, model.BlobID(br.ID)); err != nil {
			fmt.Fprintln(os.Stderr, "serve: upload failed:", err)
			continue
		}
		fmt.Printf("served on demand: %s (%d bytes)\n", br.ID, st.Size())
	}
}

// pinnedFetch GETs a blob over a long-timeout pinned connection (the server may
// long-poll while it pulls the blob from the origin device on demand).
func (c *Client) pinnedFetch(id model.BlobID, timeout time.Duration) ([]byte, int, error) {
	tc, err := pinnedTLS(c.cfg.Pin)
	if err != nil {
		return nil, 0, err
	}
	hc := &http.Client{Timeout: timeout, Transport: &http.Transport{TLSClientConfig: tc}}
	req, _ := http.NewRequest(http.MethodGet, strings.TrimRight(c.cfg.ServerURL, "/")+"/blob/"+string(id), nil)
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	resp, err := hc.Do(req)
	if err != nil {
		return nil, 0, err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		b, _ := io.ReadAll(resp.Body)
		return nil, resp.StatusCode, fmt.Errorf("%s", strings.TrimSpace(string(b)))
	}
	data, err := io.ReadAll(resp.Body)
	return data, resp.StatusCode, err
}
