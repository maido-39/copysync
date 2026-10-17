//! Content-addressed blob channel (`PUT/GET /blob/{sha256:...}`), pinned + bearer.
//!
//! Both operations retry transient failures (transport errors, timeouts,
//! 5xx/429/408) with a short backoff. A 4xx is the client's fault and is
//! returned at once. Before this there was no retry at all and the clients'
//! single 60–70s *whole-request* timeout made any large transfer on Wi-Fi fail
//! deterministically — see the per-phase timeouts in [`pull_client`] and
//! `pinning::http_client`.

use std::time::Duration;

use sha2::{Digest, Sha256};

/// Typed blob-channel failure so callers can classify without string sniffing.
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("blob {op} {status}: {body}")]
    Http { op: &'static str, status: u16, body: String },
    #[error("blob {op}: {source}")]
    Transport {
        op: &'static str,
        #[source]
        source: reqwest::Error,
    },
    #[error("blob hash mismatch: requested {requested}, got {got}")]
    HashMismatch { requested: String, got: String },
}

impl BlobError {
    /// Worth retrying (or re-queueing): anything but a definitive 4xx.
    pub fn transient(&self) -> bool {
        match self {
            BlobError::Http { status, .. } => *status >= 500 || matches!(*status, 408 | 429),
            BlobError::Transport { .. } => true,
            BlobError::HashMismatch { .. } => false,
        }
    }
}

const ATTEMPTS: u32 = 3;

fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << (attempt - 1)) // 1s, 2s
}

/// PUT bytes; the blob id is `sha256:<hex>` of exactly those bytes.
pub async fn put_blob(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    content: Vec<u8>,
) -> anyhow::Result<String> {
    let id = blob_id(&content);
    let url = format!("{}/blob/{}", base.trim_end_matches('/'), id);
    let body = bytes::Bytes::from(content); // refcounted: re-sending an attempt is a cheap clone
    let mut attempt = 0;
    loop {
        attempt += 1;
        let err = match client.put(&url).bearer_auth(token).body(body.clone()).send().await {
            Ok(resp) if resp.status().is_success() => return Ok(id),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                BlobError::Http { op: "PUT", status, body: text.trim().to_string() }
            }
            Err(e) => BlobError::Transport { op: "PUT", source: e },
        };
        if !err.transient() || attempt >= ATTEMPTS {
            return Err(err.into());
        }
        crate::engine::debug_log("blob", &format!("PUT attempt {attempt}/{ATTEMPTS} failed ({err}); retrying"));
        tokio::time::sleep(backoff(attempt)).await;
    }
}

/// PUT a file whose content address `id` (`sha256:` of exactly its bytes) is
/// already known, streaming it from disk: large E2E files are sealed to a parked
/// ciphertext file first (see `e2e::seal_stream`) and never held in memory.
pub async fn put_blob_file(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &std::path::Path,
    id: &str,
) -> anyhow::Result<()> {
    let url = format!("{}/blob/{}", base.trim_end_matches('/'), id);
    let mut attempt = 0;
    loop {
        attempt += 1;
        // A streaming body cannot be replayed, so each attempt re-opens the file.
        let file = tokio::fs::File::open(path).await?;
        let len = file.metadata().await?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let req = client
            .put(&url)
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(body);
        let err = match req.send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                BlobError::Http { op: "PUT", status, body: text.trim().to_string() }
            }
            Err(e) => BlobError::Transport { op: "PUT", source: e },
        };
        if !err.transient() || attempt >= ATTEMPTS {
            return Err(err.into());
        }
        crate::engine::debug_log("blob", &format!("PUT(file) attempt {attempt}/{ATTEMPTS} failed ({err}); retrying"));
        tokio::time::sleep(backoff(attempt)).await;
    }
}

/// GET a blob straight to `dest`, hashing as it streams (the id is verified
/// before the file is renamed into place; a mismatch leaves nothing behind).
/// Returns the byte count. For large inbound files, so a 2 GB transfer is never
/// resident in memory.
pub async fn get_blob_to_file(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    id: &str,
    dest: &std::path::Path,
) -> anyhow::Result<u64> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let url = format!("{}/blob/{}", base.trim_end_matches('/'), id);
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = std::path::PathBuf::from(part);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let err = match client.get(&url).bearer_auth(token).send().await {
            Ok(resp) if resp.status().is_success() => {
                let mut f = tokio::fs::File::create(&part).await?;
                let mut h = Sha256::new();
                let mut n: u64 = 0;
                let mut stream = resp.bytes_stream();
                let mut terr: Option<BlobError> = None;
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(b) => {
                            h.update(&b);
                            n += b.len() as u64;
                            if let Err(e) = f.write_all(&b).await {
                                drop(f);
                                let _ = tokio::fs::remove_file(&part).await;
                                return Err(e.into());
                            }
                        }
                        Err(e) => {
                            terr = Some(BlobError::Transport { op: "GET", source: e });
                            break;
                        }
                    }
                }
                f.flush().await?;
                drop(f);
                match terr {
                    Some(e) => {
                        let _ = tokio::fs::remove_file(&part).await;
                        e
                    }
                    None => {
                        let got = format!("sha256:{}", hex::encode(h.finalize()));
                        if got != id {
                            let _ = tokio::fs::remove_file(&part).await;
                            return Err(BlobError::HashMismatch { requested: id.to_string(), got }.into());
                        }
                        tokio::fs::rename(&part, dest).await?;
                        return Ok(n);
                    }
                }
            }
            Ok(resp) => BlobError::Http { op: "GET", status: resp.status().as_u16(), body: String::new() },
            Err(e) => BlobError::Transport { op: "GET", source: e },
        };
        if !err.transient() || attempt >= ATTEMPTS {
            return Err(err.into());
        }
        crate::engine::debug_log("blob", &format!("GET(file) attempt {attempt}/{ATTEMPTS} failed ({err}); retrying"));
        tokio::time::sleep(backoff(attempt)).await;
    }
}

/// GET a blob. The server may long-poll (up to ~60s) while it pulls an on-demand
/// blob from the origin device, so callers should use [`pull_client`] for those.
pub async fn get_blob(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    id: &str,
) -> anyhow::Result<Vec<u8>> {
    let url = format!("{}/blob/{}", base.trim_end_matches('/'), id);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let err = match client.get(&url).bearer_auth(token).send().await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(b) => {
                    let bytes = b.to_vec();
                    // The blob id IS the content address of the bytes: recompute and
                    // reject a mismatch. This is the integrity guarantee for the
                    // plaintext path (E2E additionally has GCM over the ciphertext).
                    let got = blob_id(&bytes);
                    if got != id {
                        return Err(BlobError::HashMismatch { requested: id.to_string(), got }.into());
                    }
                    return Ok(bytes);
                }
                Err(e) => BlobError::Transport { op: "GET", source: e },
            },
            Ok(resp) => BlobError::Http { op: "GET", status: resp.status().as_u16(), body: String::new() },
            Err(e) => BlobError::Transport { op: "GET", source: e },
        };
        if !err.transient() || attempt >= ATTEMPTS {
            return Err(err.into());
        }
        crate::engine::debug_log("blob", &format!("GET attempt {attempt}/{ATTEMPTS} failed ({err}); retrying"));
        tokio::time::sleep(backoff(attempt)).await;
    }
}

/// A reqwest client for on-demand pulls. Per-phase timeouts instead of one
/// whole-request deadline: the server's broker long-poll can take ~60s before
/// the first byte, and the body itself may be hundreds of MB on Wi-Fi.
pub fn pull_client(pin: [u8; 32]) -> reqwest::Client {
    reqwest::Client::builder()
        .use_preconfigured_tls(crate::pinning::build_config(pin))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(90))
        .build()
        .expect("reqwest pull client")
}

pub fn blob_id(content: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(content)))
}
