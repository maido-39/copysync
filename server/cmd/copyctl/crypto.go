package main

import (
	"bytes"
	"crypto/aes"
	"crypto/cipher"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"

	"golang.org/x/crypto/argon2"
)

// e2eAlg is the AEAD label carried in ClipEvent.Enc.Alg. AES-256-GCM is used
// because it is native on both the Go stdlib and the Android JDK, so the Go and
// Kotlin clients interoperate without a third-party AEAD library.
const e2eAlg = "aes-256-gcm"

// deriveKey turns a user passphrase into the 32-byte group key. The salt is
// derived from the server id so every device on the same server derives the
// same key — while the server, which never sees the passphrase, cannot.
func deriveKey(pass, serverID string) []byte {
	salt := sha256.Sum256([]byte("copysync-e2e|" + serverID))
	return argon2.IDKey([]byte(pass), salt[:], 1, 64*1024, 4, 32)
}

// keyID is a short non-secret fingerprint so receivers can detect a passphrase
// mismatch without trying to decrypt.
func keyID(key []byte) string {
	s := sha256.Sum256(key)
	return hex.EncodeToString(s[:])[:16]
}

func gcmOf(key []byte) (cipher.AEAD, error) {
	block, err := aes.NewCipher(key)
	if err != nil {
		return nil, err
	}
	return cipher.NewGCM(block) // 12-byte nonce, 16-byte tag
}

// seal returns nonce || AES-GCM(ciphertext+tag) — a self-describing blob that
// open reverses with the same key.
func seal(key, plaintext []byte) ([]byte, error) {
	aead, err := gcmOf(key)
	if err != nil {
		return nil, err
	}
	nonce := make([]byte, aead.NonceSize())
	if _, err := rand.Read(nonce); err != nil {
		return nil, err
	}
	return aead.Seal(nonce, nonce, plaintext, nil), nil
}

func open(key, raw []byte) ([]byte, error) {
	aead, err := gcmOf(key)
	if err != nil {
		return nil, err
	}
	if len(raw) < aead.NonceSize() {
		return nil, errors.New("ciphertext too short")
	}
	nonce, ct := raw[:aead.NonceSize()], raw[aead.NonceSize():]
	return aead.Open(nil, nonce, ct, nil)
}

// ---------------------------------------------------------------------------
// Chunked AEAD for large payloads (`enc.alg = "aes-256-gcm-chunked"`).
//
// A single AES-GCM call needs the whole plaintext AND the whole ciphertext in
// memory, so a 2 GB E2E file cost 4 GB of RAM on the sender and again on the
// receiver. The chunked format seals the stream 1 MiB at a time so both sides
// run in constant memory, and binds every chunk to its index + a final flag so
// a truncated, reordered or spliced blob fails to decrypt instead of silently
// yielding a shorter/different file.
//
//	header   = prefix(8 random) ‖ chunkSize(u32 BE)
//	nonce_i  = prefix ‖ u32 BE(i)                       (12 bytes)
//	aad_i    = u32 BE(i) ‖ final(0x00 | 0x01)
//	chunk_i  = AES-256-GCM(key, nonce_i, aad_i, pt_i)   (len(pt_i) + 16 bytes)
//
// Every chunk but the last carries exactly chunkSize plaintext bytes; the last
// carries 0..chunkSize and is flagged final (an empty plaintext is one final
// chunk of 16 tag bytes). The same bytes are produced by the Rust core
// (`e2e::seal_stream`) and Android (`E2eCrypto.sealStream`) — see the
// `e2e.chunked` golden vectors.

const (
	e2eAlgChunked = "aes-256-gcm-chunked"
	// chunkSize is the plaintext bytes per chunk a sender uses.
	chunkSize = 1 << 20
	// chunkedMin: payloads larger than this are sent chunked; smaller ones keep
	// the single-shot format (nothing to gain, and it stays readable by every
	// client that only speaks aes-256-gcm).
	chunkedMin = 4 << 20
	// maxChunkSize bounds the header value a receiver accepts (memory DoS guard).
	maxChunkSize = 16 << 20
	gcmTag       = 16
)

// algFor picks the AEAD label for a payload of the given plaintext size.
func algFor(size int64) string {
	if size > chunkedMin {
		return e2eAlgChunked
	}
	return e2eAlg
}

// sealStream encrypts r into w in the chunked format with a random nonce prefix.
func sealStream(key []byte, r io.Reader, w io.Writer) error {
	var prefix [8]byte
	if _, err := rand.Read(prefix[:]); err != nil {
		return err
	}
	return sealStreamWith(key, prefix, chunkSize, r, w)
}

// sealStreamWith is sealStream with a caller-chosen prefix and chunk size (the
// golden-vector generator needs determinism and small chunks).
func sealStreamWith(key []byte, prefix [8]byte, chunk uint32, r io.Reader, w io.Writer) error {
	if chunk == 0 || chunk > maxChunkSize {
		return errors.New("bad chunk size")
	}
	aead, err := gcmOf(key)
	if err != nil {
		return err
	}
	var hdr [12]byte
	copy(hdr[:8], prefix[:])
	binary.BigEndian.PutUint32(hdr[8:], chunk)
	if _, err := w.Write(hdr[:]); err != nil {
		return err
	}
	// Read chunk+1 bytes per round: the extra byte is the look-ahead that tells
	// us whether this chunk is the last one, and is carried into the next round.
	buf := make([]byte, int(chunk)+1)
	out := make([]byte, 0, int(chunk)+gcmTag)
	var nonce [12]byte
	var aad [5]byte
	copy(nonce[:8], prefix[:])
	carry := 0
	for i := uint32(0); ; i++ {
		n, rerr := io.ReadFull(r, buf[carry:])
		n += carry
		if rerr != nil && rerr != io.EOF && rerr != io.ErrUnexpectedEOF {
			return rerr
		}
		final := n <= int(chunk) // fewer than chunk+1 bytes available ⇒ last chunk
		pt := buf[:n]
		if !final {
			pt = buf[:chunk]
		}
		binary.BigEndian.PutUint32(nonce[8:], i)
		binary.BigEndian.PutUint32(aad[:4], i)
		aad[4] = 0
		if final {
			aad[4] = 1
		}
		out = aead.Seal(out[:0], nonce[:], pt, aad[:])
		if _, err := w.Write(out); err != nil {
			return err
		}
		if final {
			return nil
		}
		buf[0] = buf[chunk] // the look-ahead byte starts the next chunk
		carry = 1
		if i == ^uint32(0) {
			return errors.New("chunked stream too long")
		}
	}
}

// openStream decrypts a chunked-format stream from r into w, returning the
// plaintext length. Any truncation, reordering or tampering fails the tag.
func openStream(key []byte, r io.Reader, w io.Writer) (int64, error) {
	aead, err := gcmOf(key)
	if err != nil {
		return 0, err
	}
	var hdr [12]byte
	if _, err := io.ReadFull(r, hdr[:]); err != nil {
		return 0, errors.New("chunked ciphertext too short")
	}
	chunk := binary.BigEndian.Uint32(hdr[8:])
	if chunk == 0 || chunk > maxChunkSize {
		return 0, errors.New("bad chunk size")
	}
	full := int(chunk) + gcmTag
	buf := make([]byte, full+1)
	pt := make([]byte, 0, int(chunk))
	var nonce [12]byte
	var aad [5]byte
	copy(nonce[:8], hdr[:8])
	var total int64
	carry := 0
	for i := uint32(0); ; i++ {
		n, rerr := io.ReadFull(r, buf[carry:])
		n += carry
		if rerr != nil && rerr != io.EOF && rerr != io.ErrUnexpectedEOF {
			return total, rerr
		}
		final := n <= full
		ct := buf[:n]
		if !final {
			ct = buf[:full]
		}
		if len(ct) < gcmTag {
			return total, errors.New("chunked ciphertext truncated")
		}
		binary.BigEndian.PutUint32(nonce[8:], i)
		binary.BigEndian.PutUint32(aad[:4], i)
		aad[4] = 0
		if final {
			aad[4] = 1
		}
		var oerr error
		pt, oerr = aead.Open(pt[:0], nonce[:], ct, aad[:])
		if oerr != nil {
			return total, oerr
		}
		if _, err := w.Write(pt); err != nil {
			return total, err
		}
		total += int64(len(pt))
		if final {
			return total, nil
		}
		buf[0] = buf[full]
		carry = 1
		if i == ^uint32(0) {
			return total, errors.New("chunked stream too long")
		}
	}
}

// openAny decrypts an in-memory payload sealed with either format, picking by
// the clip's `enc.alg` ("" and "aes-256-gcm" are the single-shot format).
func openAny(key []byte, alg string, raw []byte) ([]byte, error) {
	if alg == e2eAlgChunked {
		var out bytes.Buffer
		if _, err := openStream(key, bytes.NewReader(raw), &out); err != nil {
			return nil, err
		}
		return out.Bytes(), nil
	}
	return open(key, raw)
}

// openAuto is openAny for a payload whose `enc.alg` is unknown (a bare `pull` by
// blob id): the single-shot format is tried first, then chunked. A wrong guess
// cannot succeed — GCM authenticates every byte — so this is safe.
func openAuto(key, raw []byte) ([]byte, error) {
	if pt, err := open(key, raw); err == nil {
		return pt, nil
	}
	return openAny(key, e2eAlgChunked, raw)
}
