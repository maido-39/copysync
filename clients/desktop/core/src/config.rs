//! Persisted client identity (written after pairing). Mirrors `copyctl`'s Config.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub server_url: String,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub server_id: String,
    pub device_id: String,
    pub device_name: String,
    pub token: String,
    /// base64 SPKI pin.
    pub pin: String,
    /// Optional E2E passphrase. Empty = E2E off.
    #[serde(default)]
    pub e2e_pass: String,

    /// Privacy filter: don't sync clips classified sensitive (passwords, cards, keys…).
    #[serde(default = "default_true")]
    pub exclude_sensitive: bool,
    /// Auto-delete sensitive clips from local history after N seconds (0 = keep).
    #[serde(default = "default_sensitive_ttl")]
    pub sensitive_ttl_secs: u64,
    /// Extra user regexes that also mark a clip sensitive.
    #[serde(default)]
    pub custom_patterns: Vec<String>,

    /// Global hotkey that toggles the Quick Panel history overlay (an accelerator
    /// string parsed by tauri-plugin-global-shortcut, e.g. "Control+Shift+KeyV").
    /// Empty disables the hotkey.
    #[serde(default = "default_quick_panel_shortcut")]
    pub quick_panel_shortcut: String,

    /// Wipe the OS clipboard this many seconds after applying a received clip
    /// (0 = never). Mirrors the Android auto-clear timer.
    #[serde(default)]
    pub auto_clear_secs: u64,
    /// Mark received clips so the OS clipboard history / cloud sync skips them
    /// (Windows only). Mirrors Android's "받은 항목 민감 표시".
    #[serde(default)]
    pub mark_received_sensitive: bool,

    /// Upload this device's system-operation logs (engine lifecycle, reconnects,
    /// errors, pairing) to the paired server so an operator can diagnose it
    /// without shell access. ON by default; NEVER includes clipboard content.
    /// Pre-existing configs (no field) default to ON via `default_true`.
    #[serde(default = "default_true")]
    pub telemetry: bool,
}

// NOTE: Detailed debug mode is gated by the `COPYSYNC_DEBUG=1` environment
// variable (see [`crate::engine::debug_enabled`]), which writes the verbose
// engine event log to `dirs::config_dir()/copysync/logs/engine.log`. The env
// var is the primary switch; we intentionally do NOT add a `Config` struct
// field for it here because the crate constructs `Config` via exhaustive struct
// literals (e.g. `pairing.rs`), and an env-var gate keeps this change additive
// and self-contained. `Config::debug_logging` lets a host opt in programmatically
// (e.g. from a host-side persisted setting) without that coupling.

impl Config {
    /// Host hook for turning on detailed debug logging from outside the engine
    /// (the `COPYSYNC_DEBUG` env var remains the primary switch and is additive).
    /// Defaults to off; hosts that persist their own debug toggle can call
    /// [`crate::engine::force_debug`] instead. Kept here so callers have a single
    /// documented entry point.
    pub fn debug_logging(&self) -> bool {
        false
    }
}

/// Default Quick Panel hotkey: Cmd+Shift+V on macOS, Ctrl+Shift+V elsewhere.
pub const DEFAULT_QUICK_PANEL_SHORTCUT: &str = "CommandOrControl+Shift+KeyV";

fn default_true() -> bool {
    true
}
fn default_sensitive_ttl() -> u64 {
    45
}
fn default_quick_panel_shortcut() -> String {
    DEFAULT_QUICK_PANEL_SHORTCUT.to_string()
}

impl Config {
    pub fn pin_bytes(&self) -> anyhow::Result<[u8; 32]> {
        crate::pinning::decode_pin(&self.pin)
    }

    /// Derived (key, key_id) when an E2E passphrase + server id are set.
    pub fn e2e_key(&self) -> Option<(Vec<u8>, String)> {
        if self.e2e_pass.is_empty() || self.server_id.is_empty() {
            return None;
        }
        let k = crate::e2e::derive_key(&self.e2e_pass, &self.server_id);
        let id = crate::e2e::key_id(&k);
        Some((k.to_vec(), id))
    }

    /// Compile the user's custom sensitivity patterns (invalid ones are skipped).
    pub fn custom_regexes(&self) -> Vec<regex::Regex> {
        self.custom_patterns
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect()
    }

    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Config> {
        let data = std::fs::read(path)?;
        Ok(serde_json::from_slice(&data)?)
    }

    /// Atomic save: write a sibling temp file, fsync, then rename over the target.
    /// A plain truncate-and-write could leave a half-written config if the process
    /// died mid-write (e.g. during a token rotation), which loses the whole
    /// pairing rather than just the field being changed.
    pub fn save(&self, path: impl AsRef<Path>) -> anyhow::Result<()> {
        let _g = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.save_unlocked(path.as_ref())
    }

    fn save_unlocked(&self, path: &Path) -> anyhow::Result<()> {
        use std::io::Write as _;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Unique temp name: two writers sharing one tmp file could interleave
        // into torn JSON and lose the whole pairing.
        let tmp = path.with_extension(format!("json.{}.tmp", crate::protocol::new_id()));
        {
            let mut f = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            f.write_all(&serde_json::to_vec_pretty(self)?)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Read-modify-write helper: reload the on-disk config, apply `f`, save. Use
    /// this for any field change made while an engine is running, so a stale
    /// in-memory snapshot never overwrites edits made elsewhere in the meantime.
    /// Falls back to `fallback` (typically the caller's snapshot) if the file is
    /// unreadable.
    pub fn update(
        path: impl AsRef<Path>,
        fallback: &Config,
        f: impl FnOnce(&mut Config),
    ) -> anyhow::Result<Config> {
        let _g = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = Config::load(&path).unwrap_or_else(|_| fallback.clone());
        f(&mut cfg);
        cfg.save_unlocked(path.as_ref())?;
        Ok(cfg)
    }

    /// Locked read-modify-write of an EXISTING config file (settings toggles).
    /// A separate load…save let a concurrent token rotation be overwritten by
    /// the stale copy — the device then failed auth after its next restart.
    pub fn modify(path: impl AsRef<Path>, f: impl FnOnce(&mut Config)) -> anyhow::Result<()> {
        let _g = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = Config::load(&path)?;
        f(&mut cfg);
        cfg.save_unlocked(path.as_ref())
    }
}

/// Serialises every config write in this process (engine token rotation, UI
/// settings toggles, pairing).
static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Config {
        Config {
            server_url: "https://s".into(),
            device_id: "d".into(),
            device_name: "n".into(),
            token: "t0".into(),
            pin: "p".into(),
            ..Default::default()
        }
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        sample().save(&path).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(Config::load(&path).unwrap().token, "t0");
    }

    /// The token-rotation scenario: the engine's start-time snapshot must not
    /// clobber a setting the host changed on disk in the meantime.
    #[test]
    fn update_preserves_concurrent_disk_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let snapshot = sample();
        snapshot.save(&path).unwrap();
        // Host toggles a setting after the engine took its snapshot.
        let mut host = Config::load(&path).unwrap();
        host.auto_clear_secs = 30;
        host.save(&path).unwrap();
        // Engine rotates the token via its (stale) snapshot.
        let out = Config::update(&path, &snapshot, |c| c.token = "t1".into()).unwrap();
        assert_eq!(out.token, "t1");
        assert_eq!(out.auto_clear_secs, 30, "host edit must survive the rotation");
        let disk = Config::load(&path).unwrap();
        assert_eq!((disk.token.as_str(), disk.auto_clear_secs), ("t1", 30));
    }

    #[test]
    fn update_falls_back_to_snapshot_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let out = Config::update(&path, &sample(), |c| c.token = "t1".into()).unwrap();
        assert_eq!(out.token, "t1");
        assert_eq!(Config::load(&path).unwrap().device_id, "d");
    }
}
