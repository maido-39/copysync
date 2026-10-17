//! End-to-end encryption, byte-compatible with `copyctl`'s `crypto.go` and the
//! Android `E2eCrypto.kt`: Argon2id KDF (salt = sha256("copysync-e2e|"+serverId))
//! and AES-256-GCM with a prepended 12-byte nonce (`nonce || ciphertext+tag`).

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use sha2::{Digest, Sha256};

/// AEAD label carried in `EncMeta.alg`.
pub const ALG: &str = "aes-256-gcm";

/// Derive the 32-byte group key from a passphrase + server id.
pub fn derive_key(pass: &str, server_id: &str) -> [u8; 32] {
    let salt = Sha256::digest(format!("copysync-e2e|{server_id}").as_bytes());
    let argon = Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(64 * 1024, 1, 4, Some(32)).expect("argon2 params"),
    );
    let mut out = [0u8; 32];
    argon
        .hash_password_into(pass.as_bytes(), salt.as_slice(), &mut out)
        .expect("argon2 derive");
    out
}

/// Short, non-secret fingerprint so receivers can detect a passphrase mismatch.
pub fn key_id(key: &[u8]) -> String {
    let s = Sha256::digest(key);
    hex::encode(s)[..16].to_string()
}

/// A fresh random 32-byte key — for local at-rest encryption (the history DB),
/// independent of the passphrase-derived E2E group key.
pub fn random_key() -> [u8; 32] {
    use rand::RngCore;
    let mut k = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut k);
    k
}

/// Encrypt: returns `nonce(12) || AES-256-GCM(plaintext)+tag(16)`.
pub fn seal(key: &[u8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let ct = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| anyhow::anyhow!("aes-gcm encrypt: {e}"))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Decrypt a `nonce || ciphertext+tag` blob.
pub fn open(key: &[u8], raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    if raw.len() < 12 {
        anyhow::bail!("ciphertext too short");
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(&raw[..12]);
    cipher
        .decrypt(nonce, &raw[12..])
        .map_err(|e| anyhow::anyhow!("aes-gcm decrypt: {e}"))
}

// ---------------------------------------------------------------------------
// Chunked AEAD for large payloads (`EncMeta.alg == ALG_CHUNKED`).
//
// A single AES-GCM call needs the whole plaintext AND ciphertext in memory, so a
// 2 GB E2E file cost ~4 GB of RAM on each side. The chunked format seals a
// stream 1 MiB at a time (constant memory) and binds every chunk to its index
// plus a final flag, so a truncated, reordered or spliced blob fails to decrypt
// instead of silently yielding a shorter/different file. Byte-compatible with
// copyctl's `sealStream` and Android's `E2eCrypto.sealStream` (golden vectors
// in `testdata/protocol-vectors.json`, `e2e.chunked`).
//
// ```text
// header   = prefix(8 random) ‖ chunk_size(u32 BE)
// nonce_i  = prefix ‖ u32 BE(i)                       (12 bytes)
// aad_i    = u32 BE(i) ‖ final(0x00 | 0x01)
// chunk_i  = AES-256-GCM(key, nonce_i, aad_i, pt_i)   (len(pt_i) + 16 bytes)
// ```
//
// Every chunk but the last carries exactly `chunk_size` plaintext bytes; the
// last carries 0..=chunk_size and is flagged final (an empty plaintext is one
// final chunk of 16 tag bytes).

/// AEAD label of the chunked format.
pub const ALG_CHUNKED: &str = "aes-256-gcm-chunked";
/// Plaintext bytes per chunk a sender uses.
pub const CHUNK_SIZE: u32 = 1 << 20;
/// Payloads larger than this are sent chunked; smaller ones keep the single-shot
/// format (nothing to gain, and it stays readable by aes-256-gcm-only clients).
pub const CHUNKED_MIN: u64 = 4 << 20;
/// Bound on the header's chunk size a receiver accepts (memory DoS guard).
pub const MAX_CHUNK_SIZE: u32 = 16 << 20;
const TAG: usize = 16;

/// The AEAD label for a payload of `size` plaintext bytes.
pub fn alg_for(size: u64) -> &'static str {
    if size > CHUNKED_MIN {
        ALG_CHUNKED
    } else {
        ALG
    }
}

/// Encrypt `r` into `w` in the chunked format with a random nonce prefix.
/// Returns the number of ciphertext bytes written.
pub fn seal_stream(key: &[u8], r: &mut impl std::io::Read, w: &mut impl std::io::Write) -> anyhow::Result<u64> {
    use rand::RngCore;
    let mut prefix = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut prefix);
    seal_stream_with(key, prefix, CHUNK_SIZE, r, w)
}

fn read_fill(r: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn aad_for(i: u32, fin: bool) -> [u8; 5] {
    let mut aad = [0u8; 5];
    aad[..4].copy_from_slice(&i.to_be_bytes());
    aad[4] = u8::from(fin);
    aad
}

/// [`seal_stream`] with a caller-chosen prefix and chunk size (tests/vectors).
pub fn seal_stream_with(
    key: &[u8],
    prefix: [u8; 8],
    chunk: u32,
    r: &mut impl std::io::Read,
    w: &mut impl std::io::Write,
) -> anyhow::Result<u64> {
    use aes_gcm::aead::Payload;
    if chunk == 0 || chunk > MAX_CHUNK_SIZE {
        anyhow::bail!("bad chunk size");
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let chunk = chunk as usize;
    let mut hdr = [0u8; 12];
    hdr[..8].copy_from_slice(&prefix);
    hdr[8..].copy_from_slice(&(chunk as u32).to_be_bytes());
    w.write_all(&hdr)?;
    let mut written = 12u64;
    // Read chunk+1 bytes per round: the extra byte is the look-ahead that says
    // whether this chunk is the last, and is carried into the next round.
    let mut buf = vec![0u8; chunk + 1];
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&prefix);
    let mut carry = 0usize;
    let mut i: u32 = 0;
    loop {
        let n = carry + read_fill(r, &mut buf[carry..])?;
        let fin = n <= chunk;
        let pt = if fin { &buf[..n] } else { &buf[..chunk] };
        nonce[8..].copy_from_slice(&i.to_be_bytes());
        let aad = aad_for(i, fin);
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: pt, aad: &aad })
            .map_err(|e| anyhow::anyhow!("aes-gcm encrypt: {e}"))?;
        w.write_all(&ct)?;
        written += ct.len() as u64;
        if fin {
            return Ok(written);
        }
        buf[0] = buf[chunk];
        carry = 1;
        i = i.checked_add(1).ok_or_else(|| anyhow::anyhow!("chunked stream too long"))?;
    }
}

/// Decrypt a chunked-format stream from `r` into `w`; returns the plaintext
/// length. Any truncation, reordering or tampering fails the tag.
pub fn open_stream(key: &[u8], r: &mut impl std::io::Read, w: &mut impl std::io::Write) -> anyhow::Result<u64> {
    use aes_gcm::aead::Payload;
    let mut hdr = [0u8; 12];
    if read_fill(r, &mut hdr)? != 12 {
        anyhow::bail!("chunked ciphertext too short");
    }
    let chunk = u32::from_be_bytes(hdr[8..].try_into().unwrap());
    if chunk == 0 || chunk > MAX_CHUNK_SIZE {
        anyhow::bail!("bad chunk size");
    }
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let full = chunk as usize + TAG;
    let mut buf = vec![0u8; full + 1];
    let mut nonce = [0u8; 12];
    nonce[..8].copy_from_slice(&hdr[..8]);
    let mut total = 0u64;
    let mut carry = 0usize;
    let mut i: u32 = 0;
    loop {
        let n = carry + read_fill(r, &mut buf[carry..])?;
        let fin = n <= full;
        let ct = if fin { &buf[..n] } else { &buf[..full] };
        if ct.len() < TAG {
            anyhow::bail!("chunked ciphertext truncated");
        }
        nonce[8..].copy_from_slice(&i.to_be_bytes());
        let aad = aad_for(i, fin);
        let pt = cipher
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: ct, aad: &aad })
            .map_err(|e| anyhow::anyhow!("aes-gcm decrypt (chunk {i}): {e}"))?;
        w.write_all(&pt)?;
        total += pt.len() as u64;
        if fin {
            return Ok(total);
        }
        buf[0] = buf[full];
        carry = 1;
        i = i.checked_add(1).ok_or_else(|| anyhow::anyhow!("chunked stream too long"))?;
    }
}

/// Encrypt an in-memory payload in the format `alg` names (see [`alg_for`]).
pub fn seal_any(key: &[u8], alg: &str, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    if alg == ALG_CHUNKED {
        let mut out = Vec::with_capacity(plaintext.len() + 12 + TAG * (plaintext.len() / CHUNK_SIZE as usize + 1));
        seal_stream(key, &mut std::io::Cursor::new(plaintext), &mut out)?;
        Ok(out)
    } else {
        seal(key, plaintext)
    }
}

/// Decrypt an in-memory payload sealed with either format, picking by the clip's
/// `enc.alg` (`""` and [`ALG`] are the single-shot format).
pub fn open_any(key: &[u8], alg: &str, raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    if alg == ALG_CHUNKED {
        let mut out = Vec::with_capacity(raw.len());
        open_stream(key, &mut std::io::Cursor::new(raw), &mut out)?;
        Ok(out)
    } else {
        open(key, raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let k = derive_key("hunter2", "srv_abc");
        let ct = seal(&k, b"hello world").unwrap();
        assert_ne!(&ct[12..], b"hello world"); // actually encrypted
        assert_eq!(open(&k, &ct).unwrap(), b"hello world");
    }

    #[test]
    fn wrong_key_fails() {
        let k1 = derive_key("pass1", "srv");
        let k2 = derive_key("pass2", "srv");
        let ct = seal(&k1, b"secret").unwrap();
        assert!(open(&k2, &ct).is_err());
    }

    #[test]
    fn key_id_is_16_hex() {
        let k = derive_key("p", "s");
        let id = key_id(&k);
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // Cross-implementation anchor: for fixed inputs the derived key id must equal
    // what the Go/Kotlin clients compute. The expected value is asserted by the
    // shell interop check (Go `copyctl`/snippet vs `interop e2ekey`).
    #[test]
    fn deterministic() {
        assert_eq!(key_id(&derive_key("p", "s")), key_id(&derive_key("p", "s")));
    }

    #[test]
    fn chunked_round_trip_and_tamper() {
        let key = [3u8; 32];
        for len in [0usize, 1, 31, 32, 33, 64, 100, 1000] {
            let pt: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut ct = Vec::new();
            let n = seal_stream_with(&key, [9u8; 8], 32, &mut &pt[..], &mut ct).unwrap();
            assert_eq!(n as usize, ct.len());
            // 12-byte header + one 16-byte tag per chunk
            let chunks = len.div_ceil(32).max(1);
            assert_eq!(ct.len(), 12 + len + 16 * chunks, "len={len}");
            let mut out = Vec::new();
            assert_eq!(open_stream(&key, &mut &ct[..], &mut out).unwrap() as usize, len);
            assert_eq!(out, pt);
            assert_eq!(open_any(&key, ALG_CHUNKED, &ct).unwrap(), pt);
            // truncation / bit flip / dropped final chunk all fail
            assert!(open_stream(&key, &mut &ct[..ct.len() - 1], &mut Vec::new()).is_err());
            let mut bad = ct.clone();
            bad[13] ^= 1;
            assert!(open_stream(&key, &mut &bad[..], &mut Vec::new()).is_err());
            if len > 32 {
                let last = len % 32 + 16;
                let last = if len % 32 == 0 { 48 } else { last };
                assert!(open_stream(&key, &mut &ct[..ct.len() - last], &mut Vec::new()).is_err(), "len={len}");
            }
        }
        // random-prefix API + default chunk size
        let pt = vec![7u8; 3 * 1024 * 1024 + 5];
        let mut ct = Vec::new();
        seal_stream(&key, &mut &pt[..], &mut ct).unwrap();
        assert_eq!(open_any(&key, ALG_CHUNKED, &ct).unwrap(), pt);
        assert!(open_any(&key, ALG, &ct).is_err()); // wrong alg never mis-decrypts
        assert_eq!(alg_for(CHUNKED_MIN), ALG);
        assert_eq!(alg_for(CHUNKED_MIN + 1), ALG_CHUNKED);
    }
}
