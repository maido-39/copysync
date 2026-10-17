// Package blob is a content-addressed, filesystem-backed store for large
// clipboard payloads (images, files, rich text). Blobs are addressed by
// "sha256:<hex>" and verified on write. Metadata (size, access time) lives in
// the bbolt store; the bytes live here on disk.
package blob

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync/atomic"
)

var (
	// ErrHashMismatch means the uploaded bytes did not hash to the declared id.
	ErrHashMismatch = errors.New("blob content does not match its id")
	// ErrTooLarge means the upload exceeded the configured cap.
	ErrTooLarge = errors.New("blob exceeds size cap")
	// ErrNotFound means the blob is absent.
	ErrNotFound = errors.New("blob not found")
)

var idRe = regexp.MustCompile(`^sha256:[0-9a-f]{64}$`)

// ValidID reports whether id is a well-formed content address.
func ValidID(id string) bool { return idRe.MatchString(id) }

func hexOf(id string) string { return strings.TrimPrefix(id, "sha256:") }

// FsBlobStore stores blob bytes on the filesystem under <dataDir>/blobs, sharded
// by the first two hex characters of the digest.
type FsBlobStore struct {
	root string

	// usage is the running total of stored bytes, maintained by Put/Delete and
	// re-synced by every DiskUsage walk, so the PUT handler can enforce the store
	// cap without walking the directory per request. usageKnown is false until
	// the first walk.
	usage      atomic.Int64
	usageKnown atomic.Bool
}

// NewFsBlobStore prepares the blob directory (and its temp area).
func NewFsBlobStore(dataDir string) (*FsBlobStore, error) {
	root := filepath.Join(dataDir, "blobs")
	tmpDir := filepath.Join(root, "tmp")
	if err := os.MkdirAll(tmpDir, 0o700); err != nil {
		return nil, err
	}
	// An upload interrupted by a crash / hard shutdown leaves its temp file
	// behind; nothing else ever removes it (DiskUsage skips tmp, so the cap
	// never sees it either). Sweep at startup — no upload can be in flight yet.
	if entries, err := os.ReadDir(tmpDir); err == nil {
		for _, e := range entries {
			if !e.IsDir() && strings.HasPrefix(e.Name(), "blob-") {
				_ = os.Remove(filepath.Join(tmpDir, e.Name()))
			}
		}
	}
	return &FsBlobStore{root: root}, nil
}

// pathFor maps a content address to its on-disk location. ok is false for a
// malformed id so no caller ever builds a path from untrusted input: a short id
// would panic on h[:2], and a crafted one ("sha256:../tls/key.pem") would escape
// the blob root — ids reach here from persisted records the hub wrote from
// client-supplied clip frames, not only from the validated HTTP routes.
func (s *FsBlobStore) pathFor(id string) (string, bool) {
	if !ValidID(id) {
		return "", false
	}
	h := hexOf(id)
	return filepath.Join(s.root, h[:2], h), true
}

// Has reports whether a blob exists, returning its size.
func (s *FsBlobStore) Has(id string) (int64, bool) {
	p, ok := s.pathFor(id)
	if !ok {
		return 0, false
	}
	fi, err := os.Stat(p)
	if err != nil {
		return 0, false
	}
	return fi.Size(), true
}

// Put streams r into the store, verifying the content hashes to id and enforcing
// maxBytes. It is idempotent: an already-present blob returns its size without
// rewriting.
func (s *FsBlobStore) Put(id string, r io.Reader, maxBytes int64) (int64, error) {
	if !ValidID(id) {
		return 0, ErrHashMismatch
	}
	if sz, ok := s.Has(id); ok {
		// Already stored: still hash what the caller sends. A PUT of an existing id
		// is the sender's proof that it POSSESSES the bytes (the hub widens the
		// blob's ACL on that proof — a forged clip alone cannot), so a body that
		// does not hash to the id is rejected rather than silently discarded.
		h := sha256.New()
		n, err := io.Copy(h, io.LimitReader(r, maxBytes+1))
		if err != nil {
			return 0, err
		}
		if n > maxBytes {
			return 0, ErrTooLarge
		}
		if hex.EncodeToString(h.Sum(nil)) != hexOf(id) {
			return 0, ErrHashMismatch
		}
		return sz, nil
	}
	tmp, err := os.CreateTemp(filepath.Join(s.root, "tmp"), "blob-*")
	if err != nil {
		return 0, err
	}
	tmpName := tmp.Name()
	defer func() { _ = os.Remove(tmpName) }() // harmless if already renamed away

	h := sha256.New()
	n, err := io.Copy(io.MultiWriter(tmp, h), io.LimitReader(r, maxBytes+1))
	if err != nil {
		_ = tmp.Close()
		return 0, err
	}
	if n > maxBytes {
		_ = tmp.Close()
		return 0, ErrTooLarge
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return 0, err
	}
	if err := tmp.Close(); err != nil {
		return 0, err
	}
	if hex.EncodeToString(h.Sum(nil)) != hexOf(id) {
		return 0, ErrHashMismatch
	}
	dst, _ := s.pathFor(id) // id already validated above
	if err := os.MkdirAll(filepath.Dir(dst), 0o700); err != nil {
		return 0, err
	}
	if err := os.Rename(tmpName, dst); err != nil {
		return 0, err
	}
	s.usage.Add(n)
	return n, nil
}

// ApproxUsage returns the running byte total (a full walk on first use).
func (s *FsBlobStore) ApproxUsage() int64 {
	if !s.usageKnown.Load() {
		if u, err := s.DiskUsage(); err == nil {
			return u
		}
	}
	return s.usage.Load()
}

// Open returns a seekable reader for a blob's bytes (caller must Close).
func (s *FsBlobStore) Open(id string) (io.ReadSeekCloser, int64, error) {
	p, ok := s.pathFor(id)
	if !ok {
		return nil, 0, ErrNotFound
	}
	f, err := os.Open(p)
	if err != nil {
		return nil, 0, ErrNotFound
	}
	fi, err := f.Stat()
	if err != nil {
		_ = f.Close()
		return nil, 0, err
	}
	return f, fi.Size(), nil
}

// Delete removes a blob's bytes (best effort; missing is not an error). A
// malformed id has no file to remove, so it is a no-op — the GC then drops the
// stale metadata entry, which self-heals a record written before validation.
func (s *FsBlobStore) Delete(id string) error {
	p, ok := s.pathFor(id)
	if !ok {
		return nil
	}
	var size int64
	if fi, err := os.Stat(p); err == nil {
		size = fi.Size()
	}
	if err := os.Remove(p); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	s.usage.Add(-size)
	return nil
}

// DiskUsage returns the total bytes used by stored blobs, excluding the store's
// own temp area (only that specific directory, not any path that mentions "tmp").
func (s *FsBlobStore) DiskUsage() (int64, error) {
	var total int64
	tmpDir := filepath.Join(s.root, "tmp")
	err := filepath.WalkDir(s.root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			if path == tmpDir {
				return filepath.SkipDir
			}
			return nil
		}
		if info, e := d.Info(); e == nil {
			total += info.Size()
		}
		return nil
	})
	if err == nil {
		s.usage.Store(total)
		s.usageKnown.Store(true)
	}
	return total, err
}
