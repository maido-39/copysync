//! Self-update from the paired server's release channel.
//!
//! The server publishes `<data>/releases/latest.json` plus the release files and
//! serves them ONLY to paired devices (`GET /releases/{name}`, bearer token, over
//! the same SPKI-pinned TLS as everything else). A host checks periodically; when
//! the manifest names a newer version for its platform it downloads its
//! executables, verifies size + sha256 against the manifest, swaps them in place
//! and relaunches. See `scripts/release.sh` for producing a release.
//!
//! Disable with `COPYSYNC_NO_AUTO_UPDATE=1`; `COPYSYNC_UPDATE_INTERVAL_SECS`
//! overrides the 6 h check interval (testing).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::Config;

/// This build's version (the workspace version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize, Clone, Debug)]
pub struct Asset {
    /// `<os>-<arch>`, e.g. `windows-x86_64` — see [`platform`].
    pub platform: String,
    /// Executable stem: `copysync-agent`, `copysync-gui`, `copysync-desktop`.
    pub app: String,
    /// File name under `/releases/`.
    pub file: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn parse(v: &str) -> [u64; 3] {
    let mut out = [0u64; 3];
    for (i, p) in v.trim().trim_start_matches('v').split(['.', '-', '+']).take(3).enumerate() {
        out[i] = p.parse().unwrap_or(0);
    }
    out
}

/// `cand` is a strictly newer `major.minor.patch` than `cur`.
pub fn is_newer(cand: &str, cur: &str) -> bool {
    parse(cand) > parse(cur)
}

async fn get(cfg: &Config, name: &str) -> anyhow::Result<Option<bytes::Bytes>> {
    let client = crate::pinning::http_client(cfg.pin_bytes()?);
    let url = format!("{}/releases/{}", cfg.server_url.trim_end_matches('/'), name);
    let resp = client.get(url).bearer_auth(&cfg.token).send().await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None); // no release channel on this server (or file gone)
    }
    let resp = resp.error_for_status()?;
    Ok(Some(resp.bytes().await?))
}

/// The server's current manifest, or None when it publishes no releases.
pub async fn fetch_manifest(cfg: &Config) -> anyhow::Result<Option<Manifest>> {
    match get(cfg, "latest.json").await? {
        Some(b) => Ok(Some(serde_json::from_slice(&b)?)),
        None => Ok(None),
    }
}

/// `exe.<suffix>` next to `exe` (`copysync-agent.exe` → `copysync-agent.exe.new`).
fn sibling(exe: &Path, suffix: &str) -> PathBuf {
    let mut s = exe.as_os_str().to_owned();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

/// Replace `exe` with `new`. A running Windows executable cannot be overwritten
/// or deleted but CAN be renamed, so it is moved to `.old` first (removed on the
/// next start by [`cleanup_old`]); on Unix a rename over it is atomic.
fn swap(exe: &Path, new: &Path) -> anyhow::Result<()> {
    if cfg!(windows) {
        let old = sibling(exe, "old");
        let _ = std::fs::remove_file(&old);
        if exe.exists() {
            std::fs::rename(exe, &old)?;
        }
        if let Err(e) = std::fs::rename(new, exe) {
            let _ = std::fs::rename(&old, exe); // roll back
            return Err(e.into());
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(new, exe)?;
    }
    Ok(())
}

/// Download, verify and install the manifest's assets for `apps` (`(app stem,
/// exe path)`; only executables that already exist are replaced). Returns the
/// apps that were updated. Nothing is swapped unless EVERY download verified,
/// so a host never ends up with a half-updated agent/GUI pair.
pub async fn install(cfg: &Config, m: &Manifest, apps: &[(String, PathBuf)]) -> anyhow::Result<Vec<String>> {
    let plat = platform();
    let mut staged: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    for (app, exe) in apps {
        if !exe.exists() {
            continue;
        }
        let Some(a) = m.assets.iter().find(|a| a.platform == plat && &a.app == app) else { continue };
        let Some(bytes) = get(cfg, &a.file).await? else {
            anyhow::bail!("release file {} missing on server", a.file);
        };
        if a.size != 0 && bytes.len() as u64 != a.size {
            anyhow::bail!("{}: size {} != manifest {}", a.file, bytes.len(), a.size);
        }
        let got = hex::encode(Sha256::digest(&bytes));
        if !got.eq_ignore_ascii_case(&a.sha256) {
            anyhow::bail!("{}: sha256 mismatch (got {got})", a.file);
        }
        let new = sibling(exe, "new");
        // Fails when the install dir is not user-writable (e.g. Program Files):
        // install per-user (windows/install.cmd) so updates can land.
        std::fs::write(&new, &bytes).with_context(|| format!("stage {}", new.display()))?;
        staged.push((app.clone(), exe.clone(), new));
    }
    let mut done = Vec::new();
    for (app, exe, new) in staged {
        swap(&exe, &new).with_context(|| format!("replace {}", exe.display()))?;
        done.push(app);
    }
    Ok(done)
}

/// Remove `.old` / stray `.new` files left by a previous update (call at start).
pub fn cleanup_old(exes: &[PathBuf]) {
    for exe in exes {
        let _ = std::fs::remove_file(sibling(exe, "old"));
        let _ = std::fs::remove_file(sibling(exe, "new"));
    }
}

/// Check now and every interval; on an installed update call `installed(version)`
/// (which normally notifies and restarts the host — `copysync_ipc::relaunch_and_exit`
/// for the native agent/GUI, `AppHandle::restart` for Tauri).
pub async fn run_loop(cfg_path: PathBuf, apps: Vec<(String, PathBuf)>, installed: impl Fn(&str) + Send + 'static) {
    if std::env::var("COPYSYNC_NO_AUTO_UPDATE").map(|v| v == "1").unwrap_or(false) {
        return;
    }
    cleanup_old(&apps.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>());
    let every = std::env::var("COPYSYNC_UPDATE_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(6 * 3600));
    // First check shortly after start (the engine has connected by then).
    tokio::time::sleep(every.min(Duration::from_secs(60))).await;
    loop {
        match check_once(&cfg_path, &apps).await {
            Ok(Some(v)) => installed(&v),
            Ok(None) => {}
            Err(e) => crate::engine::debug_log("update", &format!("check failed: {e:#}")),
        }
        tokio::time::sleep(every).await;
    }
}

/// One check: Some(version) when an update was installed.
pub async fn check_once(cfg_path: &Path, apps: &[(String, PathBuf)]) -> anyhow::Result<Option<String>> {
    let Ok(cfg) = Config::load(cfg_path) else { return Ok(None) }; // not paired yet
    if cfg.token.is_empty() {
        return Ok(None);
    }
    let Some(m) = fetch_manifest(&cfg).await? else { return Ok(None) };
    if !is_newer(&m.version, VERSION) {
        return Ok(None);
    }
    crate::engine::debug_log("update", &format!("release {} available (running {VERSION}) — installing", m.version));
    let done = install(&cfg, &m, apps).await?;
    if done.is_empty() {
        crate::engine::debug_log("update", &format!("release {} has no assets for {}", m.version, platform()));
        return Ok(None);
    }
    crate::engine::debug_log("update", &format!("installed {} {:?}", m.version, done));
    Ok(Some(m.version))
}

/// The executable of a sibling app next to this one (`copysync-gui` next to the
/// agent), with the platform's extension.
pub fn sibling_app(app: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.with_file_name(format!("{app}{}", std::env::consts::EXE_SUFFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0-rc1", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn swap_replaces_and_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("app.bin");
        std::fs::write(&exe, b"old").unwrap();
        let new = sibling(&exe, "new");
        std::fs::write(&new, b"new").unwrap();
        swap(&exe, &new).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!new.exists());
        cleanup_old(std::slice::from_ref(&exe));
        assert!(!sibling(&exe, "old").exists());
    }
}
