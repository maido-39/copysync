//! Tauri-free sync engine — the actor + helpers ported out of the Tauri desktop
//! `main.rs` so a native (non-WebView) client can reuse the exact same hardened
//! protocol/reconnect/crypto logic. The two Tauri couplings are abstracted away:
//!
//! * [`Emitter`] — UI sink (status/clip/roster/error/toast); the host wires it
//!   to whatever UI it has (egui, Tauri `app.emit`, …).
//! * [`EngineState`] — engine-owned shared state (history, status, roster,
//!   targets, flags, reconnect signal, paths).
//!
//! Everything else is byte-for-byte the same as the Tauri copy: the watchdog +
//! exponential backoff reconnect loop, echo-dedup, on-demand blob holds, the
//! Windows sensitive-clipboard path, and the per-failure disconnect-reason logging.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;

use crate::clipboard::{self, Image};
use crate::history::History;
use crate::protocol::{
    self, BlobRequest, ClipEvent, DeviceInfo, EncMeta, Presence, Roster, Targets,
};
use crate::{blob, e2e, pinning, privacy, ws, Config};

// ----------------------------------------------------------------- detailed debug log
//
// A process-wide, opt-in verbose event log. When enabled it appends timestamped,
// target-tagged lines to `dirs::config_dir()/copysync/logs/engine.log` (with a
// simple size-based rotation to `engine.log.1`). Enabled by either the env var
// `COPYSYNC_DEBUG=1` (also accepts `true`/`yes`/`on`) or `Config.debug = true`
// (see `set_debug_from_config`). This is the sink behind the `dlog!` macro that
// the engine + clipboard layer use so no error path is silently swallowed.

/// Global debug switch. Starts from the env var; `set_debug_from_config` can also
/// flip it on from the persisted config flag at engine start.
static DEBUG_ON: AtomicBool = AtomicBool::new(false);
/// One-time init guard for the env-var probe.
static DEBUG_INIT: std::sync::Once = std::sync::Once::new();
/// Serializes writes + rotation across the (few) threads that log.
static LOG_LOCK: Mutex<()> = Mutex::new(());

/// ~5 MB before we rotate `engine.log` → `engine.log.1`.
const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// True if detailed debug logging is enabled. Reads (and caches) `COPYSYNC_DEBUG`
/// on first call; thereafter just an atomic load.
pub fn debug_enabled() -> bool {
    DEBUG_INIT.call_once(|| {
        let on = std::env::var("COPYSYNC_DEBUG")
            .map(|v| {
                let v = v.trim().to_ascii_lowercase();
                v == "1" || v == "true" || v == "yes" || v == "on"
            })
            .unwrap_or(false);
        if on {
            DEBUG_ON.store(true, Ordering::Relaxed);
        }
    });
    DEBUG_ON.load(Ordering::Relaxed)
}

/// Turn on detailed debug logging from the host's persisted config (the
/// `COPYSYNC_DEBUG` env var still wins / is additive). Called once at engine
/// start. `Config::debug_logging()` lets a host opt in programmatically.
pub fn set_debug_from_config(cfg: &Config) {
    let _ = debug_enabled(); // ensure the env probe has run
    if cfg.debug_logging() {
        DEBUG_ON.store(true, Ordering::Relaxed);
    }
}

/// Force detailed debug logging on for the rest of the process (host opt-in,
/// e.g. from a UI toggle). The `COPYSYNC_DEBUG` env var is the primary switch;
/// this is the programmatic equivalent.
pub fn force_debug() {
    let _ = debug_enabled(); // ensure the env probe has run
    DEBUG_ON.store(true, Ordering::Relaxed);
}

/// Resolve the engine log file path, creating the parent dir. Returns None if no
/// config dir is available (then logging silently no-ops, like before).
fn log_path() -> Option<PathBuf> {
    let dir = dirs::config_dir()?.join("copysync").join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("engine.log"))
}

/// Append one already-formatted line (target + message) to the engine log with an
/// RFC3339 UTC timestamp. Never panics; failures to write are themselves dropped
/// (there is nowhere safer to report them). No-op unless debug is enabled.
/// RFC3339 UTC "now" — shared by the engine, agent and GUI logs so the three
/// files can be cross-referenced (the agent log used a bare HH:MM:SS before).
pub fn timestamp_rfc3339() -> String {
    use time::{format_description::well_known::Rfc3339, OffsetDateTime};
    OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default()
}

pub fn debug_log(target: &str, msg: &str) {
    if !debug_enabled() {
        return;
    }
    let ts = {
        use time::{format_description::well_known::Rfc3339, OffsetDateTime};
        OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default()
    };
    let line = format!("{ts} [{target}] {msg}\n");
    let _guard = LOG_LOCK.lock();
    let Some(path) = log_path() else { return };
    // Size-based rotation: keep one previous file.
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= LOG_ROTATE_BYTES {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Verbose debug logging to the engine file. `dlog!(target, "fmt", args…)`.
/// Cheap when disabled (an atomic load short-circuits before formatting).
macro_rules! dlog {
    ($target:expr, $($arg:tt)*) => {{
        if $crate::engine::debug_enabled() {
            $crate::engine::debug_log($target, &format!($($arg)*));
        }
    }};
}

/// Commands flowing into the sync actor.
pub enum Cmd {
    LocalText { text: String, html: Option<String> }, // OS-clipboard text/rich-text change
    LocalImage(Image),   // OS-clipboard image change (echo-guarded)
    SendText(String),    // explicit text send from the UI
    SendFile(String),    // explicit file send from the UI (path)
    LocalFiles(Vec<String>), // OS-clipboard file copy (CF_HDROP); echo-guarded
    SetPool(String),     // switch this device's share pool
}

/// A blob held for on-demand upload when the server asks (`blob_request`).
pub enum Hold {
    /// E2E: exact ciphertext (its sha was advertised) parked ON DISK under
    /// `data_dir/on-demand/<sha>`. On-demand is the LARGE-file path, so keeping
    /// the ciphertext in RAM (as before) meant a 2 GB video = 2 GB resident for
    /// as long as the hold lived, ×64 ring slots. The file is removed on drop
    /// (served, evicted, or engine stop).
    SealedFile(PathBuf),
    /// E2E fallback when the on-demand dir is unwritable: ciphertext in RAM.
    Sealed(Vec<u8>),
    /// Plaintext: re-read the user's file on demand.
    Plain(PathBuf),
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Hold::SealedFile(p) = self {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// What the actor keeps while DISCONNECTED (dialing, backing off). The clipboard
/// thread keeps sending `Cmd`s regardless, and before this they piled up unread
/// in the unbounded channel — every `LocalImage` a full RGBA frame — for as long
/// as the laptop was off the LAN, then all replayed in order on reconnect. Only
/// the NEWEST local clip of each kind is worth syncing once we're back (peers
/// would end up holding the last one anyway), so keep exactly that; explicit UI
/// sends are kept in order but bounded; a pool change keeps only the last.
#[derive(Default)]
struct OfflineStash {
    n: u64,
    text: Option<(u64, Instant, Cmd)>,
    image: Option<(u64, Instant, Cmd)>,
    files: Option<(u64, Instant, Cmd)>,
    pool: Option<Cmd>,
    ui: VecDeque<(u64, Instant, Cmd)>,
    dropped: usize,
}

/// Time threshold for replaying clips made while disconnected: a copy older
/// than this is stale by the time we are back and is not sent (count is already
/// bounded: one per kind + [`OfflineStash::MAX_UI`] explicit sends).
const OFFLINE_MAX_AGE: Duration = Duration::from_secs(3600);

impl OfflineStash {
    const MAX_UI: usize = 16;

    fn push(&mut self, c: Cmd) {
        self.n += 1;
        let n = self.n;
        let now = Instant::now();
        let slot = match &c {
            Cmd::LocalText { .. } => &mut self.text,
            Cmd::LocalImage(_) => &mut self.image,
            Cmd::LocalFiles(_) => &mut self.files,
            Cmd::SetPool(_) => {
                self.pool = Some(c);
                return;
            }
            Cmd::SendText(_) | Cmd::SendFile(_) => {
                self.ui.push_back((n, now, c));
                if self.ui.len() > Self::MAX_UI {
                    self.ui.pop_front();
                    self.dropped += 1;
                }
                return;
            }
        };
        if slot.replace((n, now, c)).is_some() {
            self.dropped += 1;
        }
    }

    /// Park on the command receiver, stashing everything, until the channel
    /// closes (host shutdown). Meant as a `select!` arm alongside a dial/backoff.
    async fn absorb(&mut self, rx: &mut UnboundedReceiver<Cmd>) {
        while let Some(c) = rx.recv().await {
            self.push(c);
        }
    }

    /// Everything worth replaying, in arrival order (pool change first).
    fn drain(&mut self) -> Vec<Cmd> {
        self.drain_aged(OFFLINE_MAX_AGE)
    }

    fn drain_aged(&mut self, max_age: Duration) -> Vec<Cmd> {
        let mut clips: Vec<(u64, Instant, Cmd)> = [self.text.take(), self.image.take(), self.files.take()]
            .into_iter()
            .flatten()
            .chain(self.ui.drain(..))
            .collect();
        let before = clips.len();
        clips.retain(|(_, at, _)| at.elapsed() < max_age);
        let stale = before - clips.len();
        clips.sort_by_key(|(n, _, _)| *n);
        let mut out: Vec<Cmd> = Vec::new();
        out.extend(self.pool.take());
        out.extend(clips.into_iter().map(|(_, _, c)| c));
        if self.dropped > 0 || stale > 0 {
            dlog!("engine", "offline stash: replaying {} cmd(s), {} superseded, {stale} older than {}s dropped", out.len(), self.dropped, max_age.as_secs());
        }
        self.n = 0;
        self.dropped = 0;
        out
    }
}

/// Outcome of a text-clip send on the control channel.
#[allow(clippy::large_enum_variant)] // one value per send; boxing the event buys nothing
enum SendOutcome {
    /// On the wire; the event is returned so the caller can await its ack.
    Sent(ClipEvent),
    /// Refused locally (oversize, E2E/encode failure) — surfaced, nothing sent.
    Skipped,
    /// `ws::send` failed: the control channel is down, reconnect.
    Down,
}

/// At most this many blob uploads (and the file read + E2E seal that precede
/// each) run at once. An Explorer copy of 100 files used to read all 100 into
/// memory and open 100 concurrent PUTs.
static UPLOAD_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// How long an unacknowledged text clip is worth re-sending after a reconnect.
/// Older than this, peers have most likely moved on; re-applying stale text over
/// whatever they copied since would be worse than the lost clip.
const ACK_RESEND_MAX_AGE: Duration = Duration::from_secs(60);
const PENDING_ACKS_MAX: usize = 32;
/// Reconnect wait after the server said `unauthorized` (vs. the ≤30s normal backoff).
const AUTH_REJECTED_BACKOFF: Duration = Duration::from_secs(300);

/// Result of an OFF-LOOP blob network op, sent back to the connection's `select!`
/// loop over an internal channel. Moving `put_blob`/`get_blob` off the loop (into
/// `tokio::spawn`ed workers) is what keeps `ws::recv` polled while a transfer is in
/// flight, so the WS pong/ping/watchdog arms stay live and the server doesn't reap
/// a genuinely-alive connection mid-transfer (see the on-demand long-poll case).
enum BlobResult {
    /// An on-demand advertisement prepared OFF the loop: the file was read,
    /// hashed / sealed and parked by a worker. The loop inserts the hold and
    /// sends the `T_CLIP` frame; nothing is uploaded until the server asks.
    Advertise {
        ev: ClipEvent,
        hold: Hold,
        hist_kind: &'static str,
        hist_name: String,
        /// History preview (the file name, or the cached PNG path for an image).
        hist_preview: String,
        hist_mime: String,
        hist_size: i64,
        emit_json: serde_json::Value,
        /// Image echo-dedup hash, remembered once the advertisement went out.
        echo_img_sha: Option<String>,
    },
    /// An outbound upload finished. On success the loop emits the already-built
    /// `T_CLIP` frame; on failure it surfaces the error and emits nothing.
    Upload {
        outcome: Result<(), (&'static str, String)>, // Ok(()) | Err((class, msg))
        ev: ClipEvent,
        // history bookkeeping (recorded on the loop after a successful send)
        hist_kind: &'static str,
        hist_preview: String,
        hist_mime: String,
        hist_size: i64,
        hist_name: String,
        // the {"direction":"out",...} json to emit on success
        emit_json: serde_json::Value,
        // user-facing error sink: true => emit.error, false => emit.notify
        err_via_error: bool,
        // idx 9: content hash to record in the local echo-dedup ring ONLY after a
        // successful upload+advertise (images set this; files leave it None). This
        // ties echo suppression to clips that genuinely went out, so a re-copy of
        // an image whose upload failed isn't silently swallowed.
        echo_img_sha: Option<String>,
    },
    /// An on-demand `blob_request` upload finished. On success the loop drops the
    /// hold from `on_demand` so the map can't grow without bound.
    Serve {
        id: String,
        ok: bool,
    },
    /// An inbound blob download finished. On success the loop decrypts + applies
    /// the bytes to the clipboard / history (the tail of `handle_incoming`).
    Download {
        outcome: Result<Prepared, (&'static str, String)>,
        ev: ClipEvent,
    },
}

/// An inbound blob after the OFF-LOOP work: decrypted (E2E) and, for images,
/// already decoded to RGBA, so `apply_blob` on the actor only writes the file
/// and sets the clipboard.
struct Prepared {
    body: Body,
    image: Option<Image>,
}

#[derive(Clone, Serialize, Default)]
pub struct Status {
    pub paired: bool,
    pub connected: bool,
    pub server_name: String,
    pub device_name: String,
    pub server_id: String,
    pub e2e: bool,
    pub pool: String,
    pub pools: Vec<String>,
    /// True while disconnected-but-paired and actively retrying.
    pub reconnecting: bool,
}

#[derive(Clone, Serialize, Default)]
pub struct RosterDevice {
    pub id: String,
    pub name: String,
    pub online: bool,
}

/// UI sink — the engine calls these instead of Tauri's app.emit / notify.
pub trait Emitter: Send + Sync + 'static {
    fn status(&self, s: &Status);
    fn clip(&self, payload: serde_json::Value); // the {"direction":..,"kind":..,..} json
    fn roster(&self, r: &[RosterDevice]);
    fn reconnect(&self, info: String);
    fn error(&self, msg: String); // dlog() + emit("error") sink
    fn cliplog(&self, msg: String); // emit("cliplog") verbose diagnostics
    fn notify(&self, title: &str, body: &str); // OS toast (notify()/show_toast)
}

/// Engine-owned shared state — replaces Tauri's AppState (non-Tauri fields only).
pub struct EngineState {
    pub hist: Arc<Mutex<History>>,
    pub status: Arc<Mutex<Status>>,
    pub roster: Arc<Mutex<Vec<RosterDevice>>>,
    pub targets: Arc<Mutex<Targets>>,
    pub exclude_sensitive: Arc<AtomicBool>,
    pub auto_clear_secs: Arc<AtomicU64>,
    pub mark_sensitive: Arc<AtomicBool>,
    pub reconnect: Arc<Notify>,
    pub cfg_path: PathBuf,
    pub downloads: PathBuf,
    pub data_dir: PathBuf, // for cache_outbound_image's clip-out dir
}

/// Run-lifetime state of the sync actor, shared by every helper the connection
/// loop calls. Replaces the 8–13-argument helper signatures (idx: engine Actor
/// refactor): one owner for the config/key/HTTP clients, the host-facing
/// emitter + state, the off-loop blob result channel, the per-connection
/// server limits, and the small amount of mutable bookkeeping (seq counter,
/// echo-dedup rings, on-demand holds, re-send stashes).
struct Actor {
    cfg: Config,
    key: Option<(Vec<u8>, String)>,
    http: reqwest::Client,
    pull: reqwest::Client,
    emit: Arc<dyn Emitter>,
    state: EngineState,
    blob_tx: UnboundedSender<BlobResult>,
    /// Server limits from the current connection's hello (0 = unknown).
    limits: Limits,
    seq: u64,
    recent_text: Dedup,
    recent_img: Dedup,
    recent_files: Dedup,
    on_demand: HashMap<String, Hold>,
    /// Insertion order for `on_demand`, so the bounded ring can evict the oldest
    /// advertised-but-unfetched hold (see hold_on_demand) — the leak fix.
    on_demand_order: VecDeque<String>,
    /// Uploads whose T_CLIP advertisement failed on a dead socket; re-sent at
    /// the head of the next connection (the bytes are already on the server).
    pending_uploads: Vec<BlobResult>,
    /// Text clips sent but not yet acked by the server (re-sent on reconnect).
    pending_acks: VecDeque<(Instant, ClipEvent)>,
    /// Inbound multi-file copies being assembled, by `ClipEvent.group`: every
    /// member is added to ONE clipboard file list instead of each file
    /// replacing the previous one.
    inbound_groups: HashMap<String, InboundGroup>,
    /// The pool shown before the last set_pool, restored if the server rejects it.
    pool_before_set: Option<String>,
}

/// One inbound multi-file copy: the clipboard entries so far (top-level files
/// and folders) and where each top-level folder was materialised.
struct InboundGroup {
    at: Instant,
    entries: Vec<String>,
    tops: HashMap<String, PathBuf>,
}

/// Per-connection limits the server advertises in `hello_ok`.
#[derive(Clone, Copy, Default)]
struct Limits {
    /// Files larger than this are advertised on demand (0 = always eager).
    on_demand_threshold: i64,
    /// Max WS frame the server reads; a text clip over it is refused up front.
    max_msg: i64,
    /// Max blob the server stores; a file over it is refused up front.
    blob_cap: i64,
}

impl Actor {
    fn emit(&self) -> &dyn Emitter {
        &*self.emit
    }
    fn hist(&self) -> &Arc<Mutex<History>> {
        &self.state.hist
    }
    fn targets(&self) -> Targets {
        current_targets(&self.state.targets)
    }
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
    /// `(http client, server base URL, bearer token)` for a blob worker task.
    fn blob_auth(&self, client: &reqwest::Client) -> (reqwest::Client, String, String) {
        (client.clone(), self.cfg.server_url.clone(), self.cfg.token.clone())
    }
    /// `enc` metadata for a payload of `size` plaintext bytes (None when E2E is
    /// off). Large payloads use the chunked AEAD format — see `e2e::alg_for`.
    fn enc_meta(&self, size: u64) -> Option<EncMeta> {
        self.key.as_ref().map(|(_, kid)| EncMeta { alg: e2e::alg_for(size).into(), key_id: kid.clone(), nonce: String::new() })
    }
    /// Insert an on-demand hold (see [`hold_on_demand`]), keeping an earlier hold
    /// for the same content if one is still waiting.
    fn hold(&mut self, blob_id: String, hold: Hold) {
        if self.on_demand.contains_key(&blob_id) {
            drop(hold);
        } else {
            hold_on_demand(&mut self.on_demand, &mut self.on_demand_order, blob_id, hold);
        }
    }
    fn release_hold(&mut self, id: &str) {
        if self.on_demand.remove(id).is_some() {
            self.on_demand_order.retain(|k| k != id);
        }
    }
}

fn sha_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// A content-hash echo-dedup ring entry: the hash plus the instant it was
/// recorded, so `seen` can suppress only a *recent* echo (the inbound
/// set_*→watcher round-trip) and NOT a deliberate later re-copy of identical
/// content (idx 10).
type Dedup = VecDeque<(String, Instant)>;

/// How long a remembered hash suppresses a matching clip. Long enough to swallow
/// the inbound-apply → clipboard-watcher re-read round-trip (which happens within
/// a poll tick or two, i.e. well under a second), short enough that a deliberate
/// later re-copy of the same content re-syncs (idx 10).
const ECHO_TTL: Duration = Duration::from_secs(3);

fn remember(q: &mut Dedup, sha: String) {
    let now = Instant::now();
    // Refresh the timestamp if we already hold this hash, so a fresh echo window
    // starts; otherwise append. Either way keep the ring bounded to 64.
    if let Some(slot) = q.iter_mut().find(|(x, _)| x == &sha) {
        slot.1 = now;
        return;
    }
    if q.len() >= 64 {
        q.pop_front();
    }
    q.push_back((sha, now));
}

fn seen(q: &Dedup, sha: &str) -> bool {
    q.iter()
        .any(|(x, t)| x == sha && t.elapsed() < ECHO_TTL)
}

fn preview(s: &str) -> String {
    let t: String = s.chars().take(80).collect();
    if s.chars().count() > 80 {
        format!("{t}…")
    } else {
        t
    }
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string()
}

/// Most files one copy may expand to (a folder walk); the rest are not sent.
const MAX_GROUP_FILES: usize = 1000;

/// Expand copied paths into `(absolute file, relative name)` pairs: a file keeps
/// its base name, a folder contributes every regular file below it as
/// `Folder/sub/file`. Symlinks are not followed. Returns `truncated` when the
/// walk hit `max`.
fn expand_paths(paths: &[String], max: usize) -> (Vec<(String, String)>, bool) {
    let mut out = Vec::new();
    for p in paths {
        let path = Path::new(p);
        let Ok(meta) = std::fs::symlink_metadata(path) else { continue };
        if !meta.is_dir() {
            out.push((p.clone(), file_name(p)));
        } else {
            let mut stack = vec![(path.to_path_buf(), file_name(p))];
            while let Some((dir, rel)) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&dir) else { continue };
                let mut kids: Vec<_> = rd.flatten().collect();
                kids.sort_by_key(|e| e.file_name());
                for e in kids {
                    let Ok(ft) = e.file_type() else { continue };
                    let child_rel = format!("{rel}/{}", e.file_name().to_string_lossy());
                    if ft.is_dir() {
                        stack.push((e.path(), child_rel));
                    } else if ft.is_file() {
                        out.push((e.path().to_string_lossy().into_owned(), child_rel));
                    }
                }
            }
        }
        if out.len() >= max {
            out.truncate(max);
            return (out, true);
        }
    }
    (out, false)
}

/// Sanitise an untrusted, `/`-separated relative name from a peer into path
/// components that are safe to join under the downloads folder: no empty, `.`
/// or `..` parts, no drive/ADS separators or characters Windows rejects.
fn safe_components(name: &str) -> Vec<String> {
    name.split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .map(|c| {
            let c: String = c
                .chars()
                .map(|ch| if ch.is_control() || "<>:\"|?*".contains(ch) { '_' } else { ch })
                .collect();
            let c = c.trim_end_matches(['.', ' ']).to_string();
            if c.is_empty() { "_".to_string() } else { c }
        })
        .take(32)
        .collect()
}

fn mime_of(path: &str) -> String {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Delete a (sensitive) history row after a TTL so secrets don't linger.
fn schedule_purge(hist: Arc<Mutex<History>>, id: i64, ttl_secs: u64) {
    if id < 0 || ttl_secs == 0 {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(ttl_secs)).await;
        if let Ok(h) = hist.lock() {
            let _ = h.delete(id);
        }
    });
}

/// Wipe the clipboard `secs` after a received clip — but only if it still holds
/// that exact text, so a newer copy the user made is never clobbered.
fn schedule_clear_text(expected: String, secs: u64) {
    if secs == 0 {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(secs)).await;
        if clipboard::get_text().map(|t| t == expected).unwrap_or(false) {
            let _ = clipboard::clear();
        }
    });
}

// ----------------------------------------------------------------- clipboard watcher

/// The OS-clipboard polling loop (runs on its own std::thread). Emits `Cmd`s for
/// text/image/file changes and surfaces odd/unhandled clipboard states via
/// `emit.cliplog`. Identical logic to the Tauri build.
/// Per-run clipboard watcher state: the last-seen sequence number plus per-format
/// last-hashes for echo/dedup. Threaded through [`poll_once`] so the same read
/// body serves both the event-driven (Windows) and polling (other OSes / fallback)
/// drivers below.
struct ClipState {
    last_seq: Option<u32>,
    last_text: String,
    last_img: String,
    last_files: String,
    had_rich_last: bool,
    /// Why reads are currently being skipped (disconnected RDP session, hung
    /// clipboard owner) — kept so the transition is logged once, not per poll.
    blocked_reason: Option<String>,
    /// L2: the first successful read only establishes the baseline. Whatever
    /// was on the clipboard before the engine started (possibly a password
    /// copied minutes ago) is NOT broadcast — only changes made from now on.
    primed: bool,
}

impl ClipState {
    fn new() -> Self {
        ClipState {
            last_seq: None,
            last_text: String::new(),
            last_img: String::new(),
            last_files: String::new(),
            had_rich_last: false,
            blocked_reason: None,
            primed: false
        }
    }
}

/// The OS-clipboard watcher.
///
/// Windows: **event-driven** via `AddClipboardFormatListener` (through
/// `clipboard_win::Monitor`) — a hidden message-only window that unblocks the
/// moment the clipboard changes, so there is no idle polling and no up-to-800ms
/// latency. A tiny reaper thread drops the monitor's `Shutdown` handle when the
/// engine drops the `Cmd` receiver (`tx.is_closed()`), which unblocks `recv()` so
/// this thread exits — preserving the exact self-exit contract the polling loop
/// had. If the listener can't be created we fall back to polling.
///
/// Other OSes: polling (`arboard` exposes no change event). Same read body.
pub fn clipboard_loop(tx: UnboundedSender<Cmd>, emit: Arc<dyn Emitter>) {
    // A panic anywhere in the watcher (a host emitter, an unexpected Win32
    // result) used to end this thread silently: the engine kept running, the
    // reaper kept sleeping, and local copies just stopped syncing until the
    // daemon was restarted. Catch it, log it, and rebuild the driver.
    let mut crashes: u32 = 0;
    loop {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            clipboard_loop_inner(tx.clone(), emit.clone())
        }));
        if r.is_ok() || tx.is_closed() {
            return; // clean exit (engine stopped)
        }
        crashes += 1;
        let wait = Duration::from_secs((1u64 << crashes.min(5)).min(30));
        debug_log("clipboard", &format!("watcher PANICKED (#{crashes}); restarting in {}s", wait.as_secs()));
        emit.error("클립보드 감시가 내부 오류로 중단되어 다시 시작합니다".to_string());
        std::thread::sleep(wait);
    }
}

fn clipboard_loop_inner(tx: UnboundedSender<Cmd>, emit: Arc<dyn Emitter>) {
    #[cfg(windows)]
    {
        match clipboard_win::Monitor::new() {
            Ok(mut monitor) => {
                // Reaper: translate "engine dropped rx" into a monitor shutdown so
                // the blocking recv() below returns and this thread ends. Holding a
                // tx clone does NOT keep rx alive (is_closed tracks the receiver).
                let shutdown = monitor.shutdown_channel();
                let tx_reaper = tx.clone();
                std::thread::spawn(move || {
                    while !tx_reaper.is_closed() {
                        std::thread::sleep(Duration::from_millis(1000));
                    }
                    drop(shutdown); // PostMessage → unblocks monitor.recv()
                });
                // All reads run on the guarded reader thread; THIS thread only pumps
                // the listener window's messages and signals it, so a read that
                // blocks inside GetClipboardData (hung owner) can never freeze the
                // pump, and we never stack a second blocked read behind it.
                let mut reader = GuardedReader::spawn(tx.clone(), emit.clone());
                // Process whatever is already on the clipboard at startup, then react
                // to each change event.
                reader.kick(&emit);
                loop {
                    match monitor.recv() {
                        Ok(true) => {
                            if tx.is_closed() {
                                return;
                            }
                            reader.kick(&emit);
                        }
                        Ok(false) => return, // shutdown requested (engine stopped)
                        Err(e) => {
                            debug_log("clipboard", &format!("monitor.recv error: {e}; falling back to a poll tick"));
                            if tx.is_closed() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(300));
                            reader.kick(&emit);
                        }
                    }
                }
            }
            Err(e) => {
                debug_log("clipboard", &format!("AddClipboardFormatListener unavailable ({e}); using polling watcher"));
                clipboard_poll_loop(tx, emit);
            }
        }
    }
    #[cfg(not(windows))]
    clipboard_poll_loop(tx, emit);
}

/// The clipboard READER thread for the Windows event driver, with a watchdog.
///
/// `GetClipboardData` can block forever (a hung owner's WM_RENDERFORMAT — see
/// clipboard.rs `winguard`). Running reads on their own thread means the
/// listener window's message pump keeps going and the engine keeps relaying
/// inbound clips; the watchdog tells the user WHICH app is holding things up
/// after 10s instead of the whole watcher silently dying; and `kick` never
/// queues a second read behind a blocked one. When the owner finally answers
/// (or its window is destroyed, e.g. rdpclip restarting on RDP reconnect) the
/// read returns and capture resumes without an app restart.
#[cfg(windows)]
struct GuardedReader {
    job_tx: std::sync::mpsc::Sender<()>,
    done_rx: std::sync::mpsc::Receiver<()>,
    outstanding_since: Option<Instant>,
    warned: bool,
}

#[cfg(windows)]
impl GuardedReader {
    const WARN_AFTER: Duration = Duration::from_secs(10);

    fn spawn(tx: UnboundedSender<Cmd>, emit: Arc<dyn Emitter>) -> Self {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("copysync-clip-reader".into())
            .spawn(move || {
                let mut st = ClipState::new();
                while job_rx.recv().is_ok() {
                    if tx.is_closed() {
                        return;
                    }
                    // A panic here used to kill this thread for good: kick() then
                    // silently did nothing and local capture stopped until restart.
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        poll_once(&tx, &emit, &mut st);
                        retry_uncommitted(&tx, &emit, &mut st);
                    }));
                    if r.is_err() {
                        debug_log("clipboard", "clipboard read PANICKED — reader kept alive, state reset");
                        st = ClipState::new();
                    }
                    if done_tx.send(()).is_err() {
                        return;
                    }
                }
            })
            .expect("spawn clipboard reader thread");
        GuardedReader { job_tx, done_rx, outstanding_since: None, warned: false }
    }

    /// Ask for one read of the current generation (coalesces with an in-flight one).
    fn kick(&mut self, emit: &Arc<dyn Emitter>) {
        while self.done_rx.try_recv().is_ok() {
            if self.warned {
                debug_log("clipboard", "blocked read finally returned — capture resumed");
                emit.cliplog("클립보드 소유 앱이 응답해 읽기가 재개되었습니다".to_string());
            }
            self.outstanding_since = None;
            self.warned = false;
        }
        if let Some(since) = self.outstanding_since {
            if !self.warned && since.elapsed() >= Self::WARN_AFTER {
                self.warned = true;
                let owner = clipboard::owner_name().unwrap_or_else(|| "알 수 없음".into());
                debug_log("clipboard", &format!("read blocked for {}s inside GetClipboardData; clipboard owner={owner}", since.elapsed().as_secs()));
                emit.error(format!(
                    "클립보드 읽기가 {}초 이상 응답하지 않습니다 — 클립보드 소유 앱({owner})이 지연 렌더링 요청에 답하지 않는 중입니다. 그동안 다른 앱의 복사/붙여넣기도 막힐 수 있습니다. 소유 앱(RDP면 원격 연결)이 복구되면 자동 재개됩니다.",
                    since.elapsed().as_secs()
                ));
            }
            return; // never stack a second blocked read
        }
        if self.job_tx.send(()).is_ok() {
            self.outstanding_since = Some(Instant::now());
        }
    }
}

/// Event-driver companion to [`poll_once`]. `poll_once` deliberately does NOT
/// commit a generation whose formats could not be read (clipboard locked by
/// `rdpclip` mid-relay, or by the owning app still writing) so it can be retried
/// — but the event driver then blocks in `monitor.recv()` until the NEXT change,
/// and that next change is a new copy: the locked one was simply lost. This is
/// the "sometimes a copy doesn't cross the RDP boundary" bug. So re-poll the
/// same generation with growing sleeps (~3.4s total — the span a slow RDP
/// delayed-render needs). A newer generation arriving meanwhile is handled by
/// `poll_once` itself (it reads the live sequence number every call).
#[cfg(windows)]
fn retry_uncommitted(tx: &UnboundedSender<Cmd>, emit: &Arc<dyn Emitter>, st: &mut ClipState) {
    const DELAYS_MS: [u64; 4] = [100, 300, 1000, 2000];
    for (i, d) in DELAYS_MS.iter().enumerate() {
        let cur = clipboard::seq_num();
        if cur.is_none() || cur == st.last_seq || tx.is_closed() {
            return;
        }
        std::thread::sleep(Duration::from_millis(*d));
        dlog!("clipboard", "gen: retry {}/{} after {d}ms (uncommitted generation)", i + 1, DELAYS_MS.len());
        poll_once(tx, emit, st);
    }
    if clipboard::seq_num() != st.last_seq && !tx.is_closed() {
        emit.cliplog(
            "클립보드 읽기 실패 — 재시도 후에도 잠겨 있음 (RDP 리다이렉터/다른 앱이 점유 중일 수 있음)".to_string(),
        );
    }
}

/// Polling driver: run one read every 800ms until the engine drops the receiver.
/// Used on non-Windows and as the Windows fallback if the event listener fails.
fn clipboard_poll_loop(tx: UnboundedSender<Cmd>, emit: Arc<dyn Emitter>) {
    let mut st = ClipState::new();
    // Consecutive polls in which NO format could be read. On a headless box (no
    // DISPLAY / X11 unreachable) every poll failed after a connection timeout and
    // logged a line at 0.8s intervals forever; after a few in a row we slow down
    // and say so once — a working display resets it.
    let mut unreadable: u32 = 0;
    loop {
        if poll_once(&tx, &emit, &mut st) {
            if unreadable >= 5 {
                debug_log("clipboard", "clipboard readable again — resuming 800ms polling");
            }
            unreadable = 0;
        } else {
            unreadable = unreadable.saturating_add(1);
            if unreadable == 5 {
                debug_log("clipboard", "clipboard unreadable 5 polls in a row (no display?) — polling every 10s until it recovers");
            }
        }
        let wait = if unreadable >= 5 { Duration::from_secs(10) } else { Duration::from_millis(800) };
        std::thread::sleep(wait);
        if tx.is_closed() {
            return;
        }
    }
}

/// Read the current clipboard once, diff each format against `st`, and dispatch a
/// `Cmd` for whatever genuinely changed. Shared by the event-driven and polling
/// drivers. On Windows the sequence-number guard short-circuits an unchanged
/// clipboard (so a duplicate event is cheap); elsewhere `seq_num()` is None and
/// every call reads content.
fn poll_once(tx: &UnboundedSender<Cmd>, emit: &Arc<dyn Emitter>, st: &mut ClipState) -> bool {
    // Refuse to READ while it would wedge: a disconnected RDP session or a
    // clipboard owner that is not pumping messages means GetClipboardData's
    // synchronous WM_RENDERFORMAT would never return — with the clipboard held
    // open by us, killing copy/paste for every app on the machine (see
    // clipboard.rs `winguard`). Nothing is lost: the generation stays
    // uncommitted and is read once the condition clears.
    match clipboard::read_blocked() {
        Some(why) => {
            if st.blocked_reason.as_deref() != Some(why.as_str()) {
                debug_log("clipboard", &format!("reads SUSPENDED: {why}"));
                emit.cliplog(format!("클립보드 읽기 일시 중단: {why} — 복구되면 자동 재개"));
                st.blocked_reason = Some(why);
            }
            return false;
        }
        None => {
            if st.blocked_reason.take().is_some() {
                debug_log("clipboard", "reads RESUMED");
                emit.cliplog("클립보드 읽기 재개".to_string());
            }
        }
    }
    let mut any_read_ok = true;
    let last_seq = &mut st.last_seq;
    let last_text = &mut st.last_text;
    let last_img = &mut st.last_img;
    let last_files = &mut st.last_files;
    let had_rich_last = &mut st.had_rich_last;
    let primed = &mut st.primed;
    {
        // On Windows, only touch the clipboard when its sequence number changes —
        // re-opening it every tick contends with RDP's redirector and drops copies.
        // Elsewhere seq_num() is None, so we keep polling content every tick.
        let seq = clipboard::seq_num();
        let changed = seq.is_none_or(|s| Some(s) != *last_seq);
        if changed {
            // NOTE: do NOT commit `last_seq` yet — only after at least one format
            // read succeeds. A transiently-locked clipboard generation (RDP
            // redirector / a just-copied app still holding the clipboard) would
            // otherwise be marked "seen" and lost forever; instead we let it be
            // retried on the next tick.
            let mut read_ok = false;

            // FORMAT PRIORITY FIX: probe IMAGE and FILES *before* text. Many apps
            // put a text/URL fallback alongside an image or a file list; checking
            // text first used to shadow the richer format. So: if a CF_DIBV5 image
            // or a CF_HDROP file list is present, sync that; only treat the change
            // as plain text when neither an image nor a file format is available.
            // (Per-kind last-hash is preserved so a coexisting URL text is still
            // handled on its own generation per the existing logic.)
            let img_res = clipboard::get_image();
            let files_opt = clipboard::get_files();
            let text_res = clipboard::get_text();
            let had_image = img_res.is_ok();
            let had_files = files_opt.is_some();
            let mut handled = false;

            // Per-format dedup is now DECOUPLED from a whole-generation short-circuit.
            // We evaluate image, files, and text INDEPENDENTLY against their own
            // last-hash so a coexisting format whose hash didn't change (e.g. a
            // screenshot/clipboard-history tool keeping a persistent image present)
            // can never shadow a genuinely-new text/file copy in the same generation.
            // When MULTIPLE formats are simultaneously NEW, we prefer image > files >
            // text (preserving the original "richer format wins" fix) by only sending
            // one rich format and clearing the others' last-hash so they re-sync next.
            let img_changed = match &img_res {
                Ok(img) => {
                    read_ok = true;
                    sha_hex(&img.rgba) != *last_img
                }
                Err(_) => false,
            };
            let files_changed = match &files_opt {
                Some(files) => {
                    read_ok = true;
                    files.join("\u{1}") != *last_files
                }
                None => false,
            };
            let text_changed = match &text_res {
                Ok(t) if !t.is_empty() => {
                    read_ok = true;
                    *t != *last_text
                }
                Ok(_) => { read_ok = true; false } // empty text, nothing to send
                Err(e) => { dlog!("clipboard", "gen: text read failed: {e}"); false }
            };

            if !*primed && read_ok {
                // Baseline: remember what is there without sending it.
                *primed = true;
                *last_seq = seq;
                *last_img = img_res.as_ref().ok().map(|img| sha_hex(&img.rgba)).unwrap_or_default();
                *last_files = files_opt.as_ref().map(|f| f.join("\u{1}")).unwrap_or_default();
                *last_text = text_res.as_ref().ok().filter(|t| !t.is_empty()).cloned().unwrap_or_default();
                dlog!("clipboard", "gen: BASELINE — pre-existing clipboard content recorded, not synced (img={had_image}, files={had_files}, text={})", !last_text.is_empty());
                return true;
            }
            if img_changed {
                let img = img_res.expect("img_changed implies Ok");
                *last_img = sha_hex(&img.rgba);
                // idx 3 fix: a NEW image arrived; we prefer it over any coexisting
                // text/file fallback this generation. But do NOT clear last_text/
                // last_files to empty — that would make the SAME still-present
                // companion text/file compare unequal next tick and get spuriously
                // re-synced as its own clip. Instead snapshot whatever companion is
                // currently present as "already seen", so an unchanged companion is
                // deduped next tick while a genuinely-new later change still fires.
                *last_text = text_res.as_ref().ok().filter(|t| !t.is_empty()).cloned().unwrap_or_default();
                *last_files = files_opt.as_ref().map(|f| f.join("\u{1}")).unwrap_or_default();
                let (w, hh, bytes) = (img.width, img.height, img.rgba.len());
                dlog!("clipboard", "gen: chose IMAGE {w}x{hh} ({bytes}B rgba); preferred over text/files");
                let _ = tx.send(Cmd::LocalImage(img));
                handled = true;
            } else if files_changed {
                // Windows Explorer file copy (CF_HDROP).
                let files = files_opt.clone().expect("files_changed implies Some");
                *last_files = files.join("\u{1}");
                // idx 3 fix: same as the image branch — snapshot the coexisting
                // text/image companions as already-seen instead of clearing to
                // empty, so an unchanged companion isn't spuriously re-synced next
                // tick while a genuinely-new later change still fires.
                *last_text = text_res.as_ref().ok().filter(|t| !t.is_empty()).cloned().unwrap_or_default();
                *last_img = img_res.as_ref().ok().map(|img| sha_hex(&img.rgba)).unwrap_or_default();
                dlog!("clipboard", "gen: chose FILES ({} path(s)); preferred over text", files.len());
                let _ = tx.send(Cmd::LocalFiles(files));
                handled = true;
            } else if text_changed {
                // Neither a NEW image nor a NEW file list this generation — but the
                // text genuinely changed (even if a stale image/file is still present),
                // so sync it instead of letting an unchanged rich format shadow it.
                let t = text_res.as_ref().expect("text_changed implies Ok").clone();
                *last_text = t.clone();
                // Don't clear last_img/last_files here: an unchanged coexisting
                // image/file is still valid and must NOT be force-resynced next tick.
                let html = clipboard::get_html().ok().filter(|h| !h.is_empty());
                dlog!(
                    "clipboard",
                    "gen: chose TEXT ({} chars, html={}); no NEW image/file this generation",
                    t.chars().count(),
                    html.is_some()
                );
                let _ = tx.send(Cmd::LocalText { text: t, html });
                handled = true;
            } else if had_image {
                dlog!("clipboard", "gen: IMAGE unchanged (dedup) — skip");
            } else if had_files {
                dlog!("clipboard", "gen: FILES unchanged (dedup) — skip");
            } else if matches!(&text_res, Ok(t) if !t.is_empty()) {
                dlog!("clipboard", "gen: TEXT unchanged (dedup) — skip");
            }

            // Observability: if an image/file format *was* present this generation,
            // record it so any future re-introduction of text-shadowing is visible
            // in the debug feed even when dedup meant we sent nothing. idx 13: only
            // emit on the rising edge (a rich format newly appeared) — NOT every
            // tick — so a persistent image doesn't flood the feed on non-Windows
            // where every 800ms tick is a "generation".
            let had_rich = had_image || had_files;
            if had_rich && !*had_rich_last {
                emit.cliplog(format!(
                    "클립보드 우선순위: 이미지/파일 포맷 감지 (image={had_image}, files={had_files}) → 텍스트보다 우선 동기화"
                ));
            }
            *had_rich_last = had_rich;

            any_read_ok = read_ok;
            if read_ok {
                // Only now mark this generation as consumed.
                if let Some(s) = seq {
                    *last_seq = Some(s);
                }
            } else if let Some(s) = seq {
                // Nothing readable. Three distinct cases:
                //  (a) the clipboard is genuinely EMPTY (our auto-clear, an app's
                //      EmptyClipboard) — commit, there is nothing to retry;
                //  (b) it only carries formats we cannot sync (RDP / Outlook virtual
                //      files via FileGroupDescriptorW) — tell the user once, commit;
                //  (c) it is LOCKED (rdpclip mid-relay, owner still writing) — do
                //      NOT commit: the event driver re-polls this generation
                //      (retry_uncommitted), the polling driver retries next tick.
                // (a)/(b) matter because without them the retry path would hammer
                // a locked-looking-but-actually-empty clipboard 4 more times.
                if clipboard::format_count() == Some(0) {
                    dlog!("clipboard", "gen: clipboard empty — committing");
                    *last_seq = Some(s);
                    any_read_ok = true;
                } else if let Some(names) = clipboard::get_virtual_file_names() {
                    emit.cliplog(format!(
                        "RDP/가상 파일 복사 감지: {} — CF_HDROP가 아닌 스트리밍 파일(FileContents)이라 아직 동기화하지 못합니다.",
                        names.join(", ")
                    ));
                    *last_seq = Some(s);
                } else {
                    dlog!(
                        "clipboard",
                        "gen: no format read succeeded (clipboard locked?) — NOT committing last_seq, will retry"
                    );
                }
            }

            // Diagnostics for a readable-but-unhandled generation (odd formats).
            // `list_formats()` OPENS the clipboard, so this is gated to detailed
            // debug mode and to generations we could actually read: on a locked
            // clipboard the extra opens only amplified the contention with
            // rdpclip / the owning app that caused the miss in the first place.
            if !handled && read_ok && seq.is_some() && debug_enabled() {
                let formats = clipboard::list_formats();
                dlog!("clipboard", "gen: unhandled change · formats=[{}]", formats.join(", "));
                if !formats.is_empty() {
                    emit.cliplog(format!("처리하지 못한 클립보드 변경 · 포맷=[{}]", formats.join(", ")));
                }
            }
        }
    }
    any_read_ok
}

fn current_targets(t: &Arc<Mutex<Targets>>) -> Targets {
    t.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// ----------------------------------------------------------------- the actor

/// The sync engine. Owns the WebSocket control channel: dials with pinned TLS,
/// runs the watchdog + exponential-backoff reconnect loop, and pumps `Cmd`s out /
/// frames in. Returns only when the command channel closes (host shut down).
pub async fn run(
    cfg: Config,
    state: EngineState,
    emit: Arc<dyn Emitter>,
    mut rx: UnboundedReceiver<Cmd>,
) {
    // Enable detailed debug logging from the persisted flag (env var is additive).
    set_debug_from_config(&cfg);
    dlog!(
        "engine",
        "run() start · server={} device={} e2e={} debug_enabled={}",
        cfg.server_url,
        cfg.device_name,
        cfg.e2e_key().is_some(),
        debug_enabled()
    );
    let cfg_path = state.cfg_path.clone();
    let status = state.status.clone();
    let roster = state.roster.clone();
    let reconnect = state.reconnect.clone();
    let exclude_flag = state.exclude_sensitive.clone();

    // Liveness: ping this often; reconnect if no frame arrives within the watchdog
    // (the server pings every 30s, so 75s = ~2 missed pings = a dead link).
    const WS_PING_EVERY: Duration = Duration::from_secs(30);
    const WS_WATCHDOG: Duration = Duration::from_secs(75);

    let pin = match cfg.pin_bytes() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("bad pin: {e}");
            dlog!("engine", "run() early-return: bad SPKI pin: {e}");
            set_connected(&*emit, &status, false);
            emit.error("잘못된 SPKI 핀입니다 — 설정 → 기기 페어링에서 다시 연결하세요.".to_string());
            return;
        }
    };
    let custom_res = cfg.custom_regexes();
    // idx 0 fix: the OFF-LOOP blob result channel lives for the WHOLE run, NOT
    // per-connection. A transfer that started on a prior connection (a slow
    // upload/download, or the server's up-to-60s on-demand long-poll) finishes
    // by sending its BlobResult here; if the channel were re-created per
    // connection, that result would land in a dropped receiver and be silently
    // lost — the clip would never be advertised (outbound) or applied (inbound).
    // Keeping it persistent means the result is still delivered on the NEW
    // socket.
    let (blob_tx, mut blob_rx) = tokio::sync::mpsc::unbounded_channel::<BlobResult>();
    let mut a = Actor {
        key: cfg.e2e_key(),
        http: pinning::http_client(pin),
        pull: blob::pull_client(pin),
        cfg,
        emit,
        state,
        blob_tx,
        limits: Limits::default(),
        seq: 0,
        recent_text: VecDeque::new(),
        recent_img: VecDeque::new(),
        recent_files: VecDeque::new(),
        on_demand: HashMap::new(),
        on_demand_order: VecDeque::new(),
        pending_uploads: Vec::new(),
        pending_acks: VecDeque::new(),
        inbound_groups: HashMap::new(),
        pool_before_set: None,
    };
    let mut attempt: u32 = 0;
    // Commands that arrived while disconnected (coalesced) and are replayed at
    // the head of the next connection's command stream.
    let mut offline = OfflineStash::default();
    let mut replay: VecDeque<Cmd> = VecDeque::new();
    // Stale on-demand ciphertext / half-downloaded inbound files from a previous
    // (crashed) run.
    let _ = std::fs::remove_dir_all(a.state.data_dir.join("on-demand"));
    let _ = std::fs::remove_dir_all(a.state.data_dir.join("inbound"));

    // TCP+TLS+hello can otherwise hang for minutes on a black-holed address
    // (RDP/Wi-Fi change moved the LAN) with no watchdog yet running, and a user
    // "재연결" click during that time was silently lost.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

    loop {
        dlog!("ws", "connect: dialing {} (attempt #{attempt})", a.cfg.server_url);
        let mut auth_rejected = false;
        let conn = tokio::select! {
            r = tokio::time::timeout(
                CONNECT_TIMEOUT,
                ws::connect(&a.cfg.server_url, pin, &a.cfg.device_id, &a.cfg.device_name, &a.cfg.token),
            ) => match r {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("연결 시간 초과 ({}초)", CONNECT_TIMEOUT.as_secs())),
            },
            _ = reconnect.notified() => Err(anyhow::anyhow!("사용자가 재연결을 요청함")),
            _ = offline.absorb(&mut rx) => {
                dlog!("engine", "run() return: command channel closed while dialing (host shutdown)");
                return;
            }
        };
        match conn {
            Ok((mut sock, hello)) => {
                attempt = 0;
                replay.extend(offline.drain());
                // The server rejects every plaintext clip while E2E is enforced, and
                // that rejection used to be invisible: each copy showed as "sent".
                if hello.e2e && a.key.is_none() {
                    dlog!("ws", "server enforces E2E but this device has no passphrase");
                    a.emit().error("서버가 E2E 암호화를 요구하지만 이 기기에 패스프레이즈가 없습니다 — 복사한 내용이 동기화되지 않습니다. 설정에서 E2E 패스프레이즈를 입력하세요.".to_string());
                }
                let mut e2e_reject_shown = false;
                // Re-send recent unacknowledged text clips from the previous connection.
                if !a.pending_acks.is_empty() {
                    let now = Instant::now();
                    let before = a.pending_acks.len();
                    a.pending_acks.retain(|(t, _)| now.duration_since(*t) < ACK_RESEND_MAX_AGE);
                    let stale = before - a.pending_acks.len();
                    if stale > 0 {
                        dlog!("send", "dropping {stale} unacked text clip(s) older than {}s", ACK_RESEND_MAX_AGE.as_secs());
                        a.emit().error(format!("서버 확인을 받지 못한 클립 {stale}개를 폐기했습니다 (연결 끊김 중 오래됨)"));
                    }
                    for (_, ev) in &a.pending_acks {
                        dlog!("send", "re-sending unacked text clip id={} seq={}", ev.id, ev.seq);
                        if ws::send(&mut sock, protocol::T_CLIP, ev).await.is_err() {
                            break; // the inner loop's recv will notice the dead socket
                        }
                    }
                }
                // Server limits for this connection (idx 17): a text/HTML frame over
                // `max_msg` would be rejected by the server's read pump and tear the
                // control connection down, silently losing the clip; a file over
                // `blob_cap` was advertised, pulled, PUT → 413, and the recipient
                // timed out 60s later. Both are refused up front instead.
                a.limits = Limits {
                    on_demand_threshold: hello.on_demand_threshold,
                    max_msg: hello.max_msg,
                    blob_cap: hello.blob_cap,
                };
                dlog!(
                    "ws",
                    "connect: OK · pool={} pools={:?} on_demand_threshold={} roster={} device(s)",
                    hello.pool,
                    hello.pools,
                    a.limits.on_demand_threshold,
                    hello.roster.len()
                );
                set_roster(a.emit(), &roster, hello.roster.clone());
                {
                    let mut s = status.lock().unwrap_or_else(|e| e.into_inner());
                    s.pool = hello.pool.clone();
                    s.pools = hello.pools.clone();
                    s.reconnecting = false;
                }
                set_connected(a.emit(), &status, true);
                // Liveness watchdog: ping every WS_PING_EVERY and reconnect if no
                // frame arrives within WS_WATCHDOG (the server pings every 30s).
                // Catches a silently dead TCP link — RDP/network drop, suspend.
                let mut last_recv = Instant::now();
                let mut ping_at = tokio::time::interval(WS_PING_EVERY);
                ping_at.tick().await;
                let mut watchdog = tokio::time::interval(Duration::from_secs(15));
                watchdog.tick().await;
                // idx 0 fix: re-advertise any uploads whose T_CLIP send failed on
                // a prior (now-dead) connection. The blob bytes are already on the
                // server; we just need to tell the peers about them on this fresh
                // socket. Done before entering the select! so it can't be starved.
                if !a.pending_uploads.is_empty() {
                    let stash = std::mem::take(&mut a.pending_uploads);
                    let mut requeue_failed = false;
                    for res in stash {
                        if requeue_failed {
                            // Socket already proven down this pass — keep the rest.
                            a.pending_uploads.push(res);
                            continue;
                        }
                        // Only Upload results are ever stashed (downloads/serves are
                        // not re-advertised).
                        if let BlobResult::Upload { ev, .. } = &res {
                            dlog!("send", "re-advertising pending upload seq={} blob_id={} on new connection", ev.seq, ev.blob_id);
                            if ws::send(&mut sock, protocol::T_CLIP, ev).await.is_err() {
                                dlog!("send", "re-advertise seq={}: ws::send FAILED — control channel down again", ev.seq);
                                requeue_failed = true;
                                a.pending_uploads.push(res);
                            } else {
                                a.record_upload(res);
                            }
                        }
                    }
                    if requeue_failed {
                        // Don't even enter the select! on a socket we already know
                        // is dead; fall through to the reconnect/backoff path.
                        a.emit().error("재연결 직후 제어 채널이 다시 끊겨 보류 중인 클립을 다음 연결에서 다시 시도합니다".to_string());
                        set_connected(a.emit(), &status, false);
                        attempt = attempt.saturating_add(1);
                        let delay = backoff_delay(attempt);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = reconnect.notified() => {}
                            _ = offline.absorb(&mut rx) => { return; }
                        }
                        continue;
                    }
                }
                // The OFF-LOOP blob result channel (blob_rx) is polled in this
                // select! alongside ws::recv/ping/watchdog so the WS read half keeps
                // flushing pongs while a (possibly 60s long-poll) transfer is in
                // flight, AND so a transfer that started on a previous connection
                // still delivers its result here instead of being silently dropped.
                let why: String = 'inner: loop {
                    tokio::select! {
                        _ = ping_at.tick() => {
                            dlog!("ws", "ping: sending keepalive");
                            if let Err(e) = ws::ping(&mut sock).await {
                                break 'inner format!("핑(keepalive) 전송 실패: {e}");
                            }
                        }
                        _ = watchdog.tick() => {
                            let idle = last_recv.elapsed();
                            dlog!("ws", "watchdog: tick · idle={}s (limit {}s)", idle.as_secs(), WS_WATCHDOG.as_secs());
                            if idle > WS_WATCHDOG {
                                break 'inner format!(
                                    "{}초 동안 서버 프레임 없음 — watchdog({}s) 초과로 연결 끊김 판단",
                                    idle.as_secs(), WS_WATCHDOG.as_secs()
                                );
                            }
                        }
                        _ = reconnect.notified() => break 'inner "사용자가 재연결을 요청함".to_string(),
                        // Replayed offline commands first, then the live channel.
                        cmd = async { match replay.pop_front() { Some(c) => Some(c), None => rx.recv().await } } => match cmd {
                            None => { dlog!("engine", "run() return: command channel closed (host shutdown)"); return; }
                            Some(Cmd::LocalText { text, html }) => {
                                let sha = sha_hex(text.as_bytes());
                                if seen(&a.recent_text, &sha) {
                                    dlog!("send", "LocalText SKIPPED (echo/dedup) sha={}", &sha[..16.min(sha.len())]);
                                    continue;
                                }
                                // idx 9: do NOT remember pre-send — send_text_clip
                                // records the hash only after a successful ws::send,
                                // so a clip that never reached the wire (oversize,
                                // E2E/encode error) won't suppress an identical re-copy.
                                if exclude_flag.load(Ordering::Relaxed) {
                                    if let Some(reason) = privacy::classify(&text, &custom_res) {
                                        // Privacy filter: never sync; record locally + auto-purge.
                                        let id = a.hist().lock().unwrap_or_else(|e| e.into_inner())
                                            .add(&protocol::now_ts(), "text", "me", "out", &text, "text/plain", text.len() as i64, "", "")
                                            .unwrap_or(-1);
                                        schedule_purge(a.hist().clone(), id, a.cfg.sensitive_ttl_secs);
                                        dlog!("send", "text SKIPPED by privacy filter (reason={}) — recorded locally, not synced", reason.label());
                                        a.emit().clip(serde_json::json!({"direction":"out","kind":"text","text":text,"sensitive":reason.label()}));
                                        continue;
                                    }
                                }
                                match a.send_text_clip(&mut sock, &text, html.as_deref()).await {
                                    SendOutcome::Down => break 'inner "텍스트 전송 실패 — 제어 채널 끊김".to_string(),
                                    SendOutcome::Sent(ev) => track_ack(&mut a.pending_acks, ev),
                                    SendOutcome::Skipped => {}
                                }
                            }
                            Some(Cmd::SendText(t)) => {
                                // idx 9: remember only on a successful send (inside
                                // send_text_clip), so a failed manual send no longer
                                // poisons the dedup ring against a later re-copy.
                                match a.send_text_clip(&mut sock, &t, None).await {
                                    SendOutcome::Down => break 'inner "텍스트 전송 실패 — 제어 채널 끊김".to_string(),
                                    SendOutcome::Sent(ev) => track_ack(&mut a.pending_acks, ev),
                                    SendOutcome::Skipped => {}
                                }
                            }
                            Some(Cmd::LocalImage(img)) => {
                                let sha = sha_hex(&img.rgba);
                                if seen(&a.recent_img, &sha) {
                                    dlog!("send", "LocalImage SKIPPED (echo/dedup) sha={}", &sha[..16.min(sha.len())]);
                                    continue;
                                }
                                // idx 9: do NOT remember pre-send. The sha is carried
                                // through the BlobResult::Upload and recorded only after
                                // a successful upload+advertise, so a re-copy of an image
                                // whose upload failed isn't silently swallowed.
                                // Upload runs OFF the loop; the T_CLIP frame is emitted
                                // from the blob_rx arm when the upload completes.
                                a.spawn_image_clip(img, sha);
                            }
                            Some(Cmd::SendFile(p)) => {
                                a.send_paths(&[p]);
                            }
                            Some(Cmd::LocalFiles(files)) => {
                                // Skip a file we just placed on the clipboard from an inbound clip (echo).
                                let fresh: Vec<String> = files.into_iter().filter(|p| {
                                    let echo = seen(&a.recent_files, p);
                                    if echo { dlog!("send", "LocalFiles entry SKIPPED (echo) path={p}"); }
                                    !echo
                                }).collect();
                                a.send_paths(&fresh);
                            }
                            Some(Cmd::SetPool(name)) => {
                                if ws::send(&mut sock, protocol::T_SET_POOL, &protocol::SetPool { pool: name.clone() }).await.is_err() { break 'inner "풀 설정 전송 실패".to_string(); }
                                let snap = {
                                    let mut s = status.lock().unwrap_or_else(|e| e.into_inner());
                                    a.pool_before_set = Some(std::mem::replace(&mut s.pool, name));
                                    s.clone()
                                };
                                a.emit().status(&snap);
                            }
                        },
                        frame = ws::recv(&mut sock) => match frame {
                            Ok(Some((t, d))) => {
                                last_recv = Instant::now();
                                if t == ws::KEEPALIVE {
                                    // ping/pong — liveness only.
                                    dlog!("ws", "recv: pong/keepalive");
                                } else if t == protocol::T_ACK {
                                    // Acks were dropped on the floor before: a `rejected`
                                    // (E2E enforced, bad blob id) looked exactly like success.
                                    if let Ok(ack) = serde_json::from_value::<protocol::Ack>(d) {
                                        a.pending_acks.retain(|(_, ev)| ev.id != ack.id);
                                        if ack.status == "rejected" {
                                            dlog!("recv", "ack REJECTED id={} reason={}", ack.id, ack.message);
                                            match ack.message.as_str() {
                                                "e2e_required" => {
                                                    if !e2e_reject_shown {
                                                        e2e_reject_shown = true;
                                                        a.emit().error("서버가 클립을 거부했습니다: E2E 암호화가 필요합니다 — 설정에서 E2E 패스프레이즈를 입력하세요".to_string());
                                                    }
                                                }
                                                other => a.emit().error(format!("서버가 클립을 거부했습니다 ({other})")),
                                            }
                                        } else {
                                            dlog!("recv", "ack id={} status={}", ack.id, ack.status);
                                        }
                                    }
                                } else if t == protocol::T_TOKEN_ROTATE {
                                    dlog!("ws", "recv: token_rotate");
                                    // Stage-3: persist the re-issued bearer token; the next
                                    // reconnect uses it and the server retires the old one.
                                    if let Ok(tr) = serde_json::from_value::<protocol::TokenRotate>(d) {
                                        if !tr.token.is_empty() {
                                            // Read-modify-write the file: `cfg` is this run's
                                            // start-time snapshot and the host may have changed
                                            // other fields since (settings toggles, passphrase).
                                            // Saving the snapshot whole would silently revert them.
                                            // Adopt the new token ONLY once it is on disk: using it
                                            // unsaved lets the server retire the old one, and the next
                                            // start (old token from disk) is locked out. Unsaved, the
                                            // server simply re-issues on the next connect.
                                            match Config::update(&cfg_path, &a.cfg, |c| c.token = tr.token.clone()) {
                                                Ok(_) => {
                                                    a.emit().error("토큰 회전 — 새 인증 토큰 저장됨".to_string());
                                                    a.cfg.token = tr.token;
                                                }
                                                Err(e) => {
                                                    dlog!("ws", "token_rotate: config save FAILED (keeping the old token): {e:#}");
                                                    a.emit().error(format!("토큰 회전 저장 실패 — 기존 토큰 유지: {e}"));
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    dlog!("ws", "recv: frame t={t}");
                                    a.handle_frame(t, d);
                                }
                            }
                            Ok(None) => break 'inner "서버가 연결을 종료함".to_string(),
                            Err(e) => break 'inner format!("수신 오류: {e}"),
                        },
                        // Results from OFF-LOOP blob workers (idx 1). Polling this arm
                        // alongside ws::recv is exactly what keeps the read half live
                        // (pongs flow) while a transfer is in flight.
                        Some(res) = blob_rx.recv() => match res {
                            BlobResult::Advertise { ev, hold, hist_kind, hist_name, hist_preview, hist_mime, hist_size, emit_json, echo_img_sha } => {
                                // Same content re-advertised while the earlier hold is
                                // still waiting: keep the old hold (dropping the new one
                                // removes only its own uniquely-named file).
                                a.hold(ev.blob_id.clone(), hold);
                                dlog!("send", "file seq={} name={} blob_id={} advertised on-demand → control channel", ev.seq, hist_name, ev.blob_id);
                                let res = BlobResult::Upload {
                                    outcome: Ok(()), ev, hist_kind, hist_preview, hist_mime, hist_size, hist_name,
                                    emit_json, err_via_error: false, echo_img_sha,
                                };
                                let BlobResult::Upload { ev, .. } = &res else { unreachable!() };
                                if ws::send(&mut sock, protocol::T_CLIP, ev).await.is_err() {
                                    // The hold is in place; only the advertisement is lost.
                                    // Re-advertise on the next connection like an upload.
                                    a.pending_uploads.push(res);
                                    break 'inner "파일 전송 실패 — 제어 채널 끊김(보류 후 재연결 시 재전송)".to_string();
                                }
                                a.record_upload(res);
                            }
                            res @ BlobResult::Upload { outcome: Ok(()), .. } => {
                                let BlobResult::Upload { ev, .. } = &res else { unreachable!() };
                                dlog!("send", "upload done seq={} blob_id={} → control channel", ev.seq, ev.blob_id);
                                if ws::send(&mut sock, protocol::T_CLIP, ev).await.is_err() {
                                    // idx 0 fix: the upload completed (bytes are on the
                                    // server) but the control channel just died before we
                                    // could advertise. Do NOT drop the clip — stash it so
                                    // the next connection re-advertises it (history/emit
                                    // are recorded only after a successful advertise).
                                    dlog!("send", "upload done seq={}: ws::send FAILED — stashing for re-advertise on reconnect", ev.seq);
                                    a.pending_uploads.push(res);
                                    break 'inner "클립 전송 실패 — 제어 채널 끊김(보류 후 재연결 시 재전송)".to_string();
                                }
                                a.record_upload(res);
                            }
                            BlobResult::Upload { outcome: Err((_class, msg)), err_via_error, .. } => {
                                // Blob-channel failure (not the control channel) — surface and drop.
                                if err_via_error { a.emit().error(msg); } else { a.emit().notify("CopySync", &msg); }
                            }
                            BlobResult::Serve { id, ok } => {
                                if ok {
                                    // The server pulls each advertised on-demand blob exactly once.
                                    // Drop the served hold so the map (full file-sized ciphertext for
                                    // E2E) can't grow without bound (the leak fix). Only on success,
                                    // so a failed upload can still be retried on a later request.
                                    a.release_hold(&id);
                                }
                            }
                            BlobResult::Download { outcome, ev } => match outcome {
                                // idx defense: a malformed/adversarial inbound blob
                                // (bad image decode, unexpected bytes) must not unwind
                                // the whole engine actor. catch_unwind around the sync
                                // apply so a panic is logged + the frame skipped.
                                Ok(prep) => {
                                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a.apply_blob(ev, prep)));
                                    if r.is_err() {
                                        dlog!("recv", "apply_blob PANICKED — inbound blob skipped (engine kept alive)");
                                        a.emit().error("받은 파일 처리 중 내부 오류 — 이 항목만 건너뜁니다".to_string());
                                    }
                                }
                                Err((_class, msg)) => a.emit().notify("CopySync", &msg),
                            },
                        }
                    }
                };
                dlog!("ws", "disconnect: {why}");
                a.emit().error(format!("연결 종료 — {why} · 자동 재연결 시도"));
                set_connected(a.emit(), &status, false);
            }
            Err(e) => {
                eprintln!("connect failed: {e}");
                dlog!("ws", "connect: FAILED — {e}");
                match e.downcast_ref::<ws::HelloRejected>() {
                    Some(rej) if rej.code == "unauthorized" => {
                        // Retrying the same token every 30s cannot fix a revoked or
                        // retired token; it only spams the server. Say what is wrong
                        // and back off for a long time (a manual 재연결 still works).
                        auth_rejected = true;
                        a.emit().error("서버가 이 기기의 인증을 거부했습니다 — 토큰이 만료되었거나 서버에서 기기가 삭제되었습니다. 설정 → 기기 페어링에서 다시 페어링하세요. (5분 후 자동 재시도)".to_string());
                    }
                    _ => a.emit().error(format!("연결 실패 — 재시도 중: {e}")),
                }
            }
        }
        // Exponential backoff with jitter (1→2→4…→30s), surfaced to the UI; a
        // manual "재연결" (reconnect.notified) skips the wait.
        attempt = attempt.saturating_add(1);
        let delay = if auth_rejected { AUTH_REJECTED_BACKOFF } else { backoff_delay(attempt) };
        dlog!("ws", "reconnect: backoff attempt #{attempt}, waiting {}ms", delay.as_millis());
        let snap = {
            let mut s = status.lock().unwrap_or_else(|e| e.into_inner());
            s.connected = false;
            s.reconnecting = true;
            s.clone()
        };
        a.emit().status(&snap);
        a.emit().reconnect(format!("{attempt}회 · {}초 후 재시도", delay.as_secs().max(1)));
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = reconnect.notified() => {}
            _ = offline.absorb(&mut rx) => {
                dlog!("engine", "run() return: command channel closed during backoff (host shutdown)");
                return;
            }
        }
    }
}

/// Reconnect backoff: 1, 2, 4, 8, 16, 30, 30… seconds, plus a little jitter so
/// many clients don't retry in lockstep.
pub fn backoff_delay(attempt: u32) -> Duration {
    let secs = (1u64 << attempt.min(5)).min(30);
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.subsec_millis() as u64) % 700)
        .unwrap_or(0);
    Duration::from_millis(secs * 1000 + jitter)
}

fn set_connected(emit: &dyn Emitter, status: &Arc<Mutex<Status>>, on: bool) {
    let snapshot = {
        let mut s = status.lock().unwrap_or_else(|e| e.into_inner());
        s.connected = on;
        s.clone()
    };
    emit.status(&snapshot);
}

fn set_roster(emit: &dyn Emitter, roster: &Arc<Mutex<Vec<RosterDevice>>>, devices: Vec<DeviceInfo>) {
    let list: Vec<RosterDevice> = devices
        .iter()
        .map(|d| RosterDevice {
            id: d.device.id.clone(),
            name: d.device.name.clone(),
            online: d.online,
        })
        .collect();
    *roster.lock().unwrap_or_else(|e| e.into_inner()) = list.clone();
    emit.roster(&list);
}

fn apply_presence(emit: &dyn Emitter, roster: &Arc<Mutex<Vec<RosterDevice>>>, p: Presence) {
    let snapshot = {
        let mut r = roster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = r.iter_mut().find(|x| x.id == p.device.id) {
            d.online = p.online;
            d.name = p.device.name.clone();
        } else {
            r.push(RosterDevice {
                id: p.device.id.clone(),
                name: p.device.name.clone(),
                online: p.online,
            });
        }
        r.clone()
    };
    emit.roster(&snapshot);
}

// ----------------------------------------------------------------- outbound

impl Actor {
/// Build, size-check and send one text/HTML clip on the control channel.
async fn send_text_clip(&mut self, sock: &mut ws::Ws, text: &str, html: Option<&str>) -> SendOutcome {
    let seq = self.next_seq();
    let max_msg = self.limits.max_msg;
    let emit: &dyn Emitter = &*self.emit;
    let ev = match ClipEvent::new_text(
        seq,
        text,
        html,
        self.key.as_ref().map(|(k, i)| (k.as_slice(), i.as_str())),
        current_targets(&self.state.targets),
    ) {
        Ok(e) => e,
        Err(e) => {
            dlog!("send", "text clip build FAILED (E2E seal?) — not sent: {e}");
            emit.error(format!("텍스트 클립 생성 실패(E2E 암호화?) — 전송 안 함: {e}"));
            return SendOutcome::Skipped;
        }
    };
    // idx 17: refuse a frame larger than the server's advertised read limit. With
    // E2E on, base64 of the ciphertext expands ~33%, so an oversized clip is easy
    // to hit; sending it anyway would exceed the server read limit and tear the
    // control connection down, silently losing this clip. Refuse + surface an error
    // (and do NOT record it in history as a successful send) instead. The frame is
    // encoded once here purely to measure; ws::send re-encodes identically.
    let encoded = match crate::encode(protocol::T_CLIP, &ev) {
        Ok(b) => b,
        Err(e) => {
            dlog!("send", "text seq={}: frame encode FAILED — not sent: {e}", seq);
            emit.error(format!("텍스트 클립 인코딩 실패 — 전송 안 함: {e}"));
            return SendOutcome::Skipped;
        }
    };
    if max_msg > 0 && encoded.len() as i64 > max_msg {
        dlog!(
            "send",
            "text seq={}: frame {}B exceeds server limit {}B — refusing (would drop connection)",
            seq, encoded.len(), max_msg
        );
        emit.error(format!(
            "텍스트가 서버 전송 한도({}KB)를 초과하여 동기화하지 않았습니다 ({}KB)",
            (max_msg / 1024).max(1),
            (encoded.len() as i64 / 1024).max(1)
        ));
        return SendOutcome::Skipped; // not a control-channel failure; just skip this clip
    }
    dlog!(
        "send",
        "text seq={} size={}B frame={}B hash={} html={} → control channel",
        seq, text.len(), encoded.len(), &sha_hex(text.as_bytes())[..16], html.is_some()
    );
    if ws::send(sock, protocol::T_CLIP, &ev).await.is_err() {
        dlog!("send", "text seq={}: ws::send FAILED — control channel down", seq);
        return SendOutcome::Down;
    }
    // idx 9: remember the hash ONLY after the clip actually went on the wire. The
    // early `Skipped` branches above (E2E/build, encode, max_msg refusal) must NOT
    // poison the echo ring, so an immediate re-copy of the same text that
    // previously failed to send is not silently suppressed.
    remember(&mut self.recent_text, sha_hex(text.as_bytes()));
    add_history(&self.state.hist, &ev.ts, "text", "me", "out", text, "text/plain", text.len() as i64, "", "");
    emit.clip(serde_json::json!({"direction":"out","kind":"text","text":text}));
    SendOutcome::Sent(ev)
}

/// A successfully advertised upload/on-demand hold: record its history row,
/// echo hash and host event. Only `BlobResult::Upload` is ever passed here.
fn record_upload(&mut self, res: BlobResult) {
    if let BlobResult::Upload { ev, hist_kind, hist_preview, hist_mime, hist_size, hist_name, emit_json, echo_img_sha, .. } = res {
        // idx 9: the clip finally went out — record the echo hash now (images only).
        if let Some(sha) = echo_img_sha { remember(&mut self.recent_img, sha); }
        add_history(self.hist(), &ev.ts, hist_kind, "me", "out", &hist_preview, &hist_mime, hist_size, &ev.blob_id, &hist_name);
        self.emit().clip(emit_json);
    }
}
}


/// Remember a sent text clip until the server acks it (bounded).
fn track_ack(pending: &mut VecDeque<(Instant, ClipEvent)>, ev: ClipEvent) {
    pending.push_back((Instant::now(), ev));
    while pending.len() > PENDING_ACKS_MAX {
        pending.pop_front();
    }
}

/// Cache an outbound clipboard image locally so the history can render its
/// thumbnail (inbound images already persist a file; outbound only kept a label).
fn cache_outbound_image(data_dir: &Path, png: &[u8]) -> Option<String> {
    let dir = data_dir.join("clip-out");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}.png", sha_hex(png)));
    if !path.exists() {
        std::fs::write(&path, png).ok()?;
        // This cache had no eviction at all: every screenshot ever copied stayed
        // on disk (in plaintext) for the life of the install.
        prune_dir(&dir, CLIP_OUT_MAX_FILES, CLIP_OUT_MAX_BYTES);
    }
    Some(path.to_string_lossy().into_owned())
}

const CLIP_OUT_MAX_FILES: usize = 200;
const CLIP_OUT_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// Oldest-first (by mtime) eviction until the directory is within both caps.
fn prune_dir(dir: &Path, max_files: usize, max_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            if !m.is_file() {
                return None;
            }
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if files.len() <= max_files && total <= max_bytes {
        return;
    }
    files.sort_by_key(|f| f.0);
    let mut count = files.len();
    for (_, len, p) in files {
        if count <= max_files && total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            count -= 1;
            total = total.saturating_sub(len);
        }
    }
}

/// Prepare an image clip and spawn its blob upload OFF the connection loop. The
/// full `ClipEvent` is built here (its `blob_id`/`sha256` are pure functions of the
/// payload, so no network is needed to know them); the actual `put_blob` runs in a
/// detached task and reports back via `blob_tx`, where the loop emits the `T_CLIP`
/// frame. Returns immediately so the loop keeps polling `ws::recv` (pongs flow).
impl Actor {
/// `echo_sha` (idx 9) is remembered for echo-dedup only on a successful upload.
fn spawn_image_clip(&mut self, img: Image, echo_sha: String) {
    let seq_no = self.next_seq();
    let key = self.key.clone();
    let targets = self.targets();
    let (blob_cap, threshold) = (self.limits.blob_cap, self.limits.on_demand_threshold);
    let data_dir = self.state.data_dir.clone();
    let (client, base, token) = self.blob_auth(&self.http);
    let tx = self.blob_tx.clone();
    tokio::spawn(async move {
        let _permit = UPLOAD_SEM.acquire().await;
        // PNG encode (hundreds of ms for a 4K screenshot) + E2E seal + disk cache
        // ran on the actor before, starving ws::recv of pongs. Now on a worker.
        let e2e_on = key.is_some();
        let cache_dir = data_dir.clone();
        let prepared = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, i64, String, Option<EncMeta>), String> {
            let png = clipboard::encode_png(&img).map_err(|e| format!("이미지 PNG 인코딩 실패 — 전송 안 함: {e}"))?;
            if blob_cap > 0 && png.len() as i64 > blob_cap {
                return Err(format!("이미지가 서버 허용 크기({}MB)를 초과하여 보내지 않았습니다 ({}MB)", blob_cap >> 20, png.len() >> 20));
            }
            let preview = cache_outbound_image(&cache_dir, &png).unwrap_or_else(|| "(클립보드 이미지)".into());
            let png_len = png.len() as i64;
            // The AEAD format depends on the encoded size (chunked above CHUNKED_MIN).
            let alg = e2e::alg_for(png.len() as u64);
            let enc_meta = key.as_ref().map(|(_, kid)| EncMeta { alg: alg.into(), key_id: kid.clone(), nonce: String::new() });
            let payload = match &key {
                Some((k, _)) => e2e::seal_any(k, alg, &png).map_err(|e| format!("이미지 E2E 암호화 실패 — 전송 안 함: {e}"))?,
                None => png,
            };
            Ok((payload, png_len, preview, enc_meta))
        })
        .await;
        let stub = |msg: String| BlobResult::Upload {
            outcome: Err(("permanent", msg)),
            ev: ClipEvent { seq: seq_no, name: "clipboard.png".into(), ..Default::default() },
            hist_kind: "image", hist_preview: String::new(), hist_mime: String::new(), hist_size: 0,
            hist_name: "clipboard.png".into(), emit_json: serde_json::Value::Null, err_via_error: true, echo_img_sha: None,
        };
        let (payload, png_len, preview, enc_meta) = match prepared {
            Ok(Ok(v)) => v,
            Ok(Err(msg)) => { dlog!("send", "image prepare FAILED: {msg}"); let _ = tx.send(stub(msg)); return; }
            Err(e) => { let _ = tx.send(stub(format!("이미지 준비 작업 실패: {e}"))); return; }
        };
        // blob_id and sha256 are pure functions of the payload, so the whole
        // ClipEvent is known before the upload.
        let ev = ClipEvent {
            id: protocol::new_id(),
            seq: seq_no,
            ts: protocol::now_ts(),
            mime: vec!["image/png".into()],
            name: "clipboard.png".into(),
            blob_id: blob::blob_id(&payload),
            size: png_len,
            sha256: sha_hex(&payload),
            targets,
            enc: enc_meta,
            ..Default::default()
        };
        // I-M4: an image over the server's on-demand threshold is ADVERTISED like a
        // large file instead of uploaded eagerly — the same rule every other blob
        // follows, so a 40 MB screenshot no longer forces every peer to download
        // (and auto-apply) it; recipients pull it when they want it.
        if threshold > 0 && png_len > threshold {
            let sha = ev.sha256.clone();
            let hold = match park_sealed(&data_dir, &sha, &payload) {
                Some(path) => Hold::SealedFile(path),
                None => Hold::Sealed(payload),
            };
            let ev = ClipEvent { on_demand: true, ..ev };
            let emit_json = serde_json::json!({"direction":"out","kind":"image","name":"clipboard.png","size":png_len,"onDemand":true});
            dlog!("blob", "image {png_len}B > on-demand threshold {threshold}B → advertised on demand (e2e={e2e_on}) seq={seq_no}");
            let _ = tx.send(BlobResult::Advertise {
                ev, hold, hist_kind: "image", hist_name: "clipboard.png".into(), hist_preview: preview,
                hist_mime: "image/png".into(), hist_size: png_len, emit_json, echo_img_sha: Some(echo_sha),
            });
            return;
        }
        let emit_json = serde_json::json!({"direction":"out","kind":"image","name":"clipboard.png","size":png_len});
        dlog!("blob", "image upload: {}B payload (e2e={e2e_on}) seq={seq_no}", payload.len());
        let outcome = match blob::put_blob(&client, &base, &token, payload).await {
            Ok(b) => { dlog!("blob", "image upload OK: blob_id={b}"); Ok(()) }
            Err(e) => {
                let class = classify_blob_err(&e);
                dlog!("blob", "image upload FAILED ({class}): {e}");
                Err((class, format!("이미지 blob 업로드 실패({class}) — 전송 안 함: {e}")))
            }
        };
        let _ = tx.send(BlobResult::Upload {
            outcome,
            ev,
            hist_kind: "image",
            hist_preview: preview,
            hist_mime: "image/png".to_string(),
            hist_size: png_len,
            hist_name: "clipboard.png".to_string(),
            emit_json,
            err_via_error: true,
            echo_img_sha: Some(echo_sha),
        });
    });
}

/// Prepare a file clip — entirely OFF the actor loop. Only a cheap `metadata`
/// runs here; the file read, E2E seal and hashing (which for a large file took
/// seconds on the loop and starved `ws::recv` of pongs) happen on a worker
/// under [`UPLOAD_SEM`]. On-demand files come back as a [`BlobResult::Advertise`]
/// (the loop inserts the hold and sends the small advertisement frame); eager
/// files are uploaded by the worker and come back as [`BlobResult::Upload`].
/// Send what the user copied: files as-is, folders expanded into their files
/// (relative names like `Folder/sub/a.txt`). Several entries share one `group`
/// so the receiver pastes them together.
fn send_paths(&mut self, paths: &[String]) {
    let (entries, truncated) = expand_paths(paths, MAX_GROUP_FILES);
    if truncated {
        self.emit().notify("CopySync", &format!("파일이 너무 많아 처음 {MAX_GROUP_FILES}개만 보냅니다"));
    }
    let group = if entries.len() > 1 || entries.iter().any(|(_, rel)| rel.contains('/')) {
        protocol::new_id()
    } else {
        String::new()
    };
    for (abs, rel) in entries {
        self.send_file_clip(&abs, &rel, &group);
    }
}

fn send_file_clip(&mut self, path: &str, name: &str, group: &str) {
    let emit = self.emit();
    let (threshold, blob_cap) = (self.limits.on_demand_threshold, self.limits.blob_cap);
    let p = Path::new(path);
    let meta = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) => {
            dlog!("send", "file metadata FAILED path={path}: {e}");
            emit.notify("CopySync", &format!("파일을 열 수 없습니다: {e}"));
            return;
        }
    };
    let size = meta.len() as i64;
    let name = name.to_string();
    let group = group.to_string();
    let mime = mime_of(path);
    let kind = if mime.starts_with("image/") { "image" } else { "file" };
    // The server stores the CIPHERTEXT: 12-byte header/nonce + a 16-byte tag per
    // 1 MiB chunk on top of the plaintext. Compare that, or a file just under the
    // cap is advertised and its PUT is then refused (recipient times out).
    let wire = if self.key.is_some() { size + 12 + 16 * (size / (1 << 20) + 1) } else { size };
    if blob_cap > 0 && wire > blob_cap {
        dlog!("send", "file {name} ({size}B, {wire}B on the wire) exceeds server blob cap ({blob_cap}B) — not sent");
        emit.notify("CopySync", &format!("'{name}'이(가) 서버 허용 크기({}MB)를 초과하여 보내지 않았습니다 ({}MB)", blob_cap >> 20, size >> 20));
        return;
    }
    let on_demand_mode = threshold > 0 && size > threshold;
    dlog!(
        "send",
        "file path={path} name={name} mime={mime} size={size}B on_demand={on_demand_mode} e2e={}",
        self.key.is_some()
    );

    let seq_no = self.next_seq();
    let key = self.key.clone();
    let targets = self.targets();
    let enc_meta = self.enc_meta(size as u64);
    let p = p.to_path_buf();
    let data_dir = self.state.data_dir.clone();
    let (client, base, token) = self.blob_auth(&self.http);
    let tx = self.blob_tx.clone();
    let emit_json = serde_json::json!({"direction":"out","kind":kind,"name":name,"size":size,"onDemand":on_demand_mode});
    let fail = {
        let name = name.clone();
        move |msg: String| BlobResult::Upload {
            outcome: Err(("permanent", msg)),
            ev: ClipEvent { seq: seq_no, name: name.clone(), ..Default::default() },
            hist_kind: kind, hist_preview: String::new(), hist_mime: String::new(), hist_size: 0,
            hist_name: name, emit_json: serde_json::Value::Null, err_via_error: false, echo_img_sha: None,
        }
    };
    if on_demand_mode {
        // On-demand: a worker reads + seals (E2E) or hashes the file and parks the
        // ciphertext; the loop then inserts the hold and advertises. Nothing is
        // uploaded until the server asks (blob_request).
        tokio::spawn(async move {
            let _permit = UPLOAD_SEM.acquire().await;
            let prepared = tokio::task::spawn_blocking(move || -> Result<(Hold, String), String> {
                match &key {
                    Some((k, _)) if size as u64 > e2e::CHUNKED_MIN => {
                        // Chunked AEAD streamed straight into the parked file: the
                        // plaintext is never read whole, the ciphertext never built in RAM.
                        let (path, sha) = park_sealed_stream(k, &p, &data_dir)?;
                        Ok((Hold::SealedFile(path), sha))
                    }
                    Some((k, _)) => {
                        let data = std::fs::read(&p).map_err(|e| format!("읽기 실패: {e}"))?;
                        let ct = e2e::seal(k, &data).map_err(|e| format!("파일 E2E 암호화 실패 — 전송 안 함: {e}"))?;
                        drop(data);
                        let sha = sha_hex(&ct);
                        let hold = match park_sealed(&data_dir, &sha, &ct) {
                            Some(path) => Hold::SealedFile(path),
                            None => Hold::Sealed(ct),
                        };
                        Ok((hold, sha))
                    }
                    None => {
                        let sha = file_sha_hex(&p).map_err(|e| format!("읽기 실패: {e}"))?;
                        Ok((Hold::Plain(p), sha))
                    }
                }
            })
            .await;
            let (hold, sha) = match prepared {
                Ok(Ok(v)) => v,
                Ok(Err(msg)) => { dlog!("send", "on-demand prepare FAILED seq={seq_no}: {msg}"); let _ = tx.send(fail(msg)); return; }
                Err(e) => { let _ = tx.send(fail(format!("파일 준비 작업 실패: {e}"))); return; }
            };
            let ev = ClipEvent {
                id: protocol::new_id(), seq: seq_no, ts: protocol::now_ts(),
                mime: vec![mime.clone()], name: name.clone(), blob_id: format!("sha256:{sha}"), size,
                sha256: sha, on_demand: true, targets, enc: enc_meta, group,
                ..Default::default()
            };
            let _ = tx.send(BlobResult::Advertise {
                ev, hold, hist_kind: kind, hist_preview: name.clone(), hist_name: name, hist_mime: mime, hist_size: size, emit_json,
                echo_img_sha: None,
            });
        });
    } else {
        // Eager: a worker reads + seals, builds the event from the payload's own
        // hash, uploads, and reports back; the loop then sends the T_CLIP frame.
        // Above CHUNKED_MIN the payload stays on disk end to end: chunked-sealed
        // into a parked file (E2E) or hashed in place (plaintext), then streamed
        // by put_blob_file — a 2 GB file no longer needs 2–4 GB of RAM.
        tokio::spawn(async move {
            let _permit = UPLOAD_SEM.acquire().await;
            let prepared = tokio::task::spawn_blocking(move || -> Result<EagerSrc, String> {
                let big = size as u64 > e2e::CHUNKED_MIN;
                match (&key, big) {
                    (Some((k, _)), true) => {
                        let (path, sha) = park_sealed_stream(k, &p, &data_dir)?;
                        Ok(EagerSrc::File { path, sha, temp: true })
                    }
                    (Some((k, _)), false) => {
                        let data = std::fs::read(&p).map_err(|e| format!("읽기 실패: {e}"))?;
                        Ok(EagerSrc::Mem(e2e::seal(k, &data).map_err(|e| format!("파일 E2E 암호화 실패 — 전송 안 함: {e}"))?))
                    }
                    (None, true) => {
                        let sha = file_sha_hex(&p).map_err(|e| format!("읽기 실패: {e}"))?;
                        Ok(EagerSrc::File { path: p, sha, temp: false })
                    }
                    (None, false) => Ok(EagerSrc::Mem(std::fs::read(&p).map_err(|e| format!("읽기 실패: {e}"))?)),
                }
            })
            .await;
            let src = match prepared {
                Ok(Ok(v)) => v,
                Ok(Err(msg)) => { dlog!("send", "eager prepare FAILED seq={seq_no}: {msg}"); let _ = tx.send(fail(msg)); return; }
                Err(e) => { let _ = tx.send(fail(format!("파일 준비 작업 실패: {e}"))); return; }
            };
            let (blob_id, sha256, payload_len) = match &src {
                EagerSrc::Mem(v) => (blob::blob_id(v), sha_hex(v), v.len() as u64),
                EagerSrc::File { path, sha, .. } => (
                    format!("sha256:{sha}"),
                    sha.clone(),
                    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
                ),
            };
            let ev = ClipEvent {
                id: protocol::new_id(), seq: seq_no, ts: protocol::now_ts(),
                mime: vec![mime.clone()], name: name.clone(), blob_id, size,
                sha256, targets, enc: enc_meta, group,
                ..Default::default()
            };
            dlog!("blob", "file upload: {payload_len}B payload seq={seq_no} streamed={}", matches!(src, EagerSrc::File { .. }));
            let put = match src {
                EagerSrc::Mem(v) => blob::put_blob(&client, &base, &token, v).await.map(|_| ()),
                EagerSrc::File { path, temp, .. } => {
                    let r = blob::put_blob_file(&client, &base, &token, &path, &ev.blob_id).await;
                    if temp {
                        let _ = std::fs::remove_file(&path);
                    }
                    r
                }
            };
            let outcome = match put {
                Ok(()) => { dlog!("blob", "file upload OK: blob_id={}", ev.blob_id); Ok(()) }
                Err(e) => {
                    let class = classify_blob_err(&e);
                    dlog!("blob", "file upload FAILED ({class}): {e}");
                    Err((class, format!("업로드 실패({class}): {e}")))
                }
            };
            let _ = tx.send(BlobResult::Upload {
                outcome,
                ev,
                hist_kind: kind,
                hist_preview: name.clone(),
                hist_mime: mime,
                hist_size: size,
                hist_name: name,
                emit_json,
                err_via_error: false, // file upload errors go to emit.notify
                echo_img_sha: None,   // files don't use the image echo ring
            });
        });
    }
}

}

/// Write on-demand ciphertext to `data_dir/on-demand/<sha>.<rand>` so the hold
/// does not pin the whole file in RAM. The name is unique per hold: two holds for
/// the same content (re-advertised before the first was served) must not share a
/// file, since dropping either hold removes its file. None if unwritable.
fn park_sealed(data_dir: &Path, sha: &str, ct: &[u8]) -> Option<PathBuf> {
    let dir = data_dir.join("on-demand");
    std::fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = dir.join(format!("{sha}.{}", protocol::new_id()));
    std::fs::write(&path, ct).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Some(path)
}

/// Where an eager upload's bytes come from (see `send_file_clip`).
enum EagerSrc {
    Mem(Vec<u8>),
    /// A file whose sha256 is already known; `temp` = a parked ciphertext file
    /// this upload owns and deletes afterwards.
    File { path: PathBuf, sha: String, temp: bool },
}

/// `std::io::Write` adaptor that hashes everything it forwards.
struct HashWriter<W: std::io::Write> {
    w: W,
    h: Sha256,
}

impl<W: std::io::Write> std::io::Write for HashWriter<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = self.w.write(b)?;
        self.h.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

/// Chunked-AEAD seal `src` straight into a parked file under
/// `data_dir/on-demand/`, hashing the ciphertext on the way (the blob id).
/// Constant memory; returns `(parked path, ciphertext sha256 hex)`.
fn park_sealed_stream(key: &[u8], src: &Path, data_dir: &Path) -> Result<(PathBuf, String), String> {
    let dir = data_dir.join("on-demand");
    std::fs::create_dir_all(&dir).map_err(|e| format!("임시 폴더 생성 실패: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = dir.join(format!("{}.sealing", protocol::new_id()));
    let mut input = std::fs::File::open(src).map_err(|e| format!("읽기 실패: {e}"))?;
    let out = std::fs::File::create(&tmp).map_err(|e| format!("임시 파일 생성 실패: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    let mut w = HashWriter { w: std::io::BufWriter::new(out), h: Sha256::new() };
    let sealed = e2e::seal_stream(key, &mut input, &mut w).and_then(|_| {
        use std::io::Write;
        w.flush().map_err(Into::into)
    });
    if let Err(e) = sealed {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("파일 E2E 암호화 실패 — 전송 안 함: {e}"));
    }
    let sha = hex::encode(w.h.finalize());
    let path = dir.join(format!("{sha}.{}", protocol::new_id()));
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("임시 파일 이름 변경 실패: {e}")
    })?;
    Ok((path, sha))
}

/// `dir/name`, or `dir/name (1).ext`, `(2)`… if that already exists.
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    for i in 1..10_000 {
        let cand = dir.join(format!("{stem} ({i}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    first
}

/// Insert an on-demand hold, keeping the map bounded to a small insertion-ordered
/// ring so a blob that is advertised but never fetched can't accumulate without
/// bound (the leak fix). Re-advertising the same content is a no-op resize since
/// it reuses the same key. Holds are also dropped right after they're served.
fn hold_on_demand(
    map: &mut HashMap<String, Hold>,
    order: &mut VecDeque<String>,
    key: String,
    hold: Hold,
) {
    // idx 10: keep the ring generous so a realistic multi-file burst doesn't evict
    // a still-unfetched hold before the recipient's lazy blob_request arrives. Bound
    // it (Sealed holds keep full ciphertext in RAM) but well above a typical batch.
    const MAX_HOLDS: usize = 64;
    if map.insert(key.clone(), hold).is_none() {
        order.push_back(key);
        while order.len() > MAX_HOLDS {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
    }
}

/// Classify a blob-upload/-download failure as transient (worth retrying — a
/// network blip, server 5xx, timeout, rate-limit) vs permanent (a 4xx the client
/// caused — too large, bad request, unauthorized). Best-effort string sniffing of
/// the `anyhow` error from `blob::put_blob`/`get_blob`, which embeds the HTTP
/// status (e.g. "blob PUT 413: …") or a reqwest transport message.
fn classify_blob_err(e: &anyhow::Error) -> &'static str {
    // Typed path (blob.rs errors): exact, no string sniffing. A "404" inside a
    // file size used to misclassify a transport error as permanent.
    if let Some(be) = e.downcast_ref::<blob::BlobError>() {
        return if be.transient() { "transient" } else { "permanent" };
    }
    let s = e.to_string().to_ascii_lowercase();
    // 4xx the client caused → permanent (don't hammer the server).
    for code in ["400", "401", "403", "404", "413", "422"] {
        if s.contains(code) {
            return "permanent";
        }
    }
    // Explicitly-retryable HTTP statuses + transport-level failures → transient.
    if s.contains("408")
        || s.contains("429")
        || s.contains("500")
        || s.contains("502")
        || s.contains("503")
        || s.contains("504")
        || s.contains("timeout")
        || s.contains("timed out")
        || s.contains("connection")
        || s.contains("connect")
        || s.contains("reset")
        || s.contains("refused")
        || s.contains("dns")
        || s.contains("tls")
        || s.contains("eof")
    {
        return "transient";
    }
    // Unknown → assume transient (safer to allow a retry than to drop silently).
    "transient"
}

fn file_sha_hex(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

// ----------------------------------------------------------------- inbound

/// Handle one inbound control frame. Blob-bearing clips spawn their `get_blob`
/// download OFF the loop (so `ws::recv` keeps being polled and pongs flow during
/// the server's up-to-60s on-demand long-poll); a `blob_request` likewise spawns
/// its `put_blob` upload off the loop. Text clips (no network) are applied inline.
impl Actor {
fn handle_frame(&mut self, t: String, d: serde_json::Value) {
    let emit = self.emit.clone();
    let emit = &*emit;
    match t.as_str() {
        protocol::T_CLIP => {
            match serde_json::from_value::<ClipEvent>(d) {
                Ok(ev) => {
                    dlog!("recv", "clip: kind={} blob={} on_demand={} origin={} size={}", ev.kind(), ev.is_blob(), ev.on_demand, ev.origin_device, ev.size);
                    if ev.is_blob() {
                        // Download off the loop; the loop applies the bytes when the
                        // BlobResult::Download arrives (see apply_blob).
                        dlog!("recv", "blob pull spawn: blob_id={} ({}B advertised)", ev.blob_id, ev.size);
                        let (client, base, token) = self.blob_auth(&self.pull);
                        let tx = self.blob_tx.clone();
                        let key = self.key.clone();
                        // A grouped image (one of several copied files) is pasted as a file,
                        // so it is not decoded.
                        let is_image = ev.group.is_empty() && ev.mime.first().map(|m| m.starts_with("image/")).unwrap_or(false);
                        // Large non-image files stream disk-to-disk (download →
                        // chunked decrypt → rename into Downloads); images must be
                        // decoded from memory anyway.
                        let to_file = !is_image && ev.size as u64 > e2e::CHUNKED_MIN;
                        let inbound_dir = self.state.data_dir.join("inbound");
                        tokio::spawn(async move {
                            let enc = ev.enc.clone();
                            let bid = ev.blob_id.clone();
                            let pulled: Result<InboundSrc, anyhow::Error> = if to_file {
                                let _ = tokio::fs::create_dir_all(&inbound_dir).await;
                                let tmp = inbound_dir.join(format!("{}.{}", bid.trim_start_matches("sha256:"), protocol::new_id()));
                                blob::get_blob_to_file(&client, &base, &token, &bid, &tmp).await.map(|n| InboundSrc::File(tmp, n))
                            } else {
                                blob::get_blob(&client, &base, &token, &bid).await.map(InboundSrc::Mem)
                            };
                            let outcome = match pulled {
                                Ok(src) => {
                                    dlog!("recv", "blob pull OK: {}B (to_file={to_file})", src.len());
                                    // Decrypt + image decode here (a worker), not on the actor:
                                    // a 30 MB PNG decode stalled ws::recv for its duration.
                                    match tokio::task::spawn_blocking(move || prepare_inbound(src, enc, &key, is_image, &bid)).await {
                                        Ok(r) => r,
                                        Err(e) => Err(("permanent", format!("받은 파일 처리 작업 실패: {e}"))),
                                    }
                                }
                                Err(e) => {
                                    let class = classify_blob_err(&e);
                                    dlog!("recv", "blob pull FAILED ({class}) blob_id={}: {e}", ev.blob_id);
                                    Err((class, format!("파일 받기 실패({class}): {e}")))
                                }
                            };
                            let _ = tx.send(BlobResult::Download { outcome, ev });
                        });
                    } else {
                        // idx defense: apply the inbound text/HTML clip under
                        // catch_unwind so a malformed crypto/base64/clipboard payload
                        // logs + is skipped instead of unwinding the engine actor.
                        // (handle_incoming_text is fully synchronous — no await — so it
                        // is safe to catch_unwind around.)
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.handle_incoming_text(ev)));
                        if r.is_err() {
                            dlog!("recv", "handle_incoming_text PANICKED — inbound clip skipped (engine kept alive)");
                            emit.error("받은 클립 처리 중 내부 오류 — 이 항목만 건너뜁니다".to_string());
                        }
                    }
                }
                Err(e) => { dlog!("recv", "clip decode FAILED: {e}"); emit.error(format!("받은 클립 디코딩 실패: {e}")); }
            }
        }
        protocol::T_BLOB_REQUEST => {
            if let Ok(br) = serde_json::from_value::<BlobRequest>(d) {
                if let Some(hold) = self.on_demand.get(&br.id) {
                    dlog!("blob", "blob_request: serving held blob id={}", br.id);
                    // Read + upload entirely OFF the loop (a multi-GB on-demand file
                    // used to be read here, on the actor). The hold is dropped from
                    // on_demand by the loop on a successful Serve.
                    let src: Result<Vec<u8>, PathBuf> = match hold {
                        Hold::Sealed(b) => Ok(b.clone()),
                        Hold::SealedFile(p) | Hold::Plain(p) => Err(p.clone()),
                    };
                    let (client, base, token) = self.blob_auth(&self.http);
                    let tx = self.blob_tx.clone();
                    let id = br.id.clone();
                    tokio::spawn(async move {
                        let _permit = UPLOAD_SEM.acquire().await;
                        // File holds are STREAMED under the advertised id (on-demand is the
                        // large-file path: reading a 2 GB hold into RAM per request, ×3
                        // concurrent, is how it ran out of memory). A plaintext file edited
                        // since it was advertised no longer hashes to the id, so the server
                        // rejects it instead of storing it under the wrong address.
                        let put = match src {
                            Ok(b) => blob::put_blob(&client, &base, &token, b).await.map(|_| ()),
                            Err(p) => blob::put_blob_file(&client, &base, &token, &p, &id).await,
                        };
                        let ok = match put {
                            Ok(()) => { dlog!("blob", "blob_request upload OK id={id}"); true }
                            Err(e) => { let class = classify_blob_err(&e); dlog!("blob", "blob_request upload FAILED ({class}) id={id}: {e}"); false }
                        };
                        let _ = tx.send(BlobResult::Serve { id, ok });
                    });
                } else {
                    // idx 10: the server asked for an on-demand blob we no longer
                    // hold (evicted from the bounded ring before the recipient
                    // fetched it, or already served). Surface it instead of only
                    // logging, so a dropped large/E2E clip is observable rather than
                    // silently lost (the recipient's pull then 504s).
                    dlog!("blob", "blob_request: no held blob for id={} (already gone?)", br.id);
                    emit.error(format!(
                        "요청받은 파일을 더 이상 보관하고 있지 않습니다 (대기 중 제거됨) — 다시 복사해 주세요 (id={})",
                        br.id
                    ));
                }
            }
        }
        protocol::T_ROSTER => {
            if let Ok(r) = serde_json::from_value::<Roster>(d) {
                set_roster(emit, &self.state.roster, r.devices);
            }
        }
        protocol::T_PRESENCE => {
            if let Ok(p) = serde_json::from_value::<Presence>(d) {
                apply_presence(emit, &self.state.roster, p);
            }
        }
        protocol::T_ERROR => {
            // Non-fatal server errors were dropped: a rejected pool name left the
            // UI showing a pool the server never applied.
            if let Ok(e) = serde_json::from_value::<protocol::HelloErr>(d) {
                dlog!("ws", "server error: {} {}", e.code, e.message);
                if e.code == "bad_pool" {
                    if let Some(prev) = self.pool_before_set.take() {
                        let snap = {
                            let mut s = self.state.status.lock().unwrap_or_else(|e| e.into_inner());
                            s.pool = prev;
                            s.clone()
                        };
                        emit.status(&snap);
                    }
                }
                emit.error(format!("서버 오류: {} ({})", e.message, e.code));
            }
        }
        _ => {}
    }
}
}

/// Where a pulled blob's bytes are: in memory, or in a temp file under
/// `data_dir/inbound/` (large non-image transfers).
enum InboundSrc {
    Mem(Vec<u8>),
    File(PathBuf, u64),
}

impl InboundSrc {
    fn len(&self) -> u64 {
        match self {
            InboundSrc::Mem(v) => v.len() as u64,
            InboundSrc::File(_, n) => *n,
        }
    }
}

/// The decrypted body `apply_blob` persists: bytes, or an already-written temp
/// file (plus its length) that is renamed into Downloads.
enum Body {
    Mem(Vec<u8>),
    File(PathBuf, u64),
}

/// Decrypt (E2E) and, for images, decode an inbound blob. Runs on a worker.
/// A file source is decrypted disk-to-disk (chunked AEAD) so the plaintext is
/// never resident in memory; the single-shot format still needs one pass in RAM.
fn prepare_inbound(
    src: InboundSrc,
    enc: Option<EncMeta>,
    key: &Option<(Vec<u8>, String)>,
    is_image: bool,
    blob_id: &str,
) -> Result<Prepared, (&'static str, String)> {
    let cleanup = |src: &InboundSrc| {
        if let InboundSrc::File(p, _) = src {
            let _ = std::fs::remove_file(p);
        }
    };
    let body = match (&enc, key) {
        (Some(meta), Some((k, kid))) => {
            // Surface a precise "different passphrase" diagnostic when the sender's
            // key_id is known and doesn't match ours (parity with Android).
            if !meta.key_id.is_empty() && &meta.key_id != kid {
                dlog!("recv", "no matching E2E key for blob: sender kid={} local kid={} blob_id={blob_id}", meta.key_id, kid);
                cleanup(&src);
                return Err(("permanent", format!("다른 암호로 암호화된 파일을 받았습니다 (keyId={})", meta.key_id)));
            }
            let opened: anyhow::Result<Body> = match &src {
                InboundSrc::Mem(data) => e2e::open_any(k, &meta.alg, data).map(Body::Mem),
                InboundSrc::File(ct_path, _) => {
                    let mut pt_path = ct_path.as_os_str().to_owned();
                    pt_path.push(".pt");
                    let pt_path = PathBuf::from(pt_path);
                    let r = (|| -> anyhow::Result<u64> {
                        let out = std::fs::File::create(&pt_path)?;
                        let mut w = std::io::BufWriter::new(out);
                        let n = if meta.alg == e2e::ALG_CHUNKED {
                            let mut input = std::io::BufReader::new(std::fs::File::open(ct_path)?);
                            e2e::open_stream(k, &mut input, &mut w)?
                        } else {
                            let pt = e2e::open(k, &std::fs::read(ct_path)?)?;
                            std::io::Write::write_all(&mut w, &pt)?;
                            pt.len() as u64
                        };
                        std::io::Write::flush(&mut w)?;
                        Ok(n)
                    })();
                    match r {
                        Ok(n) => Ok(Body::File(pt_path, n)),
                        Err(e) => {
                            let _ = std::fs::remove_file(&pt_path);
                            Err(e)
                        }
                    }
                }
            };
            cleanup(&src);
            match opened {
                Ok(b) => b,
                Err(e) => {
                    dlog!("recv", "blob decrypt FAILED (wrong passphrase / ciphertext / alg={}) blob_id={blob_id}: {e}", meta.alg);
                    return Err(("permanent", "받은 파일을 복호화할 수 없습니다 (암호문?)".to_string()));
                }
            }
        }
        (Some(_), None) => {
            dlog!("recv", "blob is encrypted but no E2E key set — cannot apply");
            cleanup(&src);
            return Err(("permanent", "암호화된 파일을 받았지만 암호문이 설정되지 않았습니다".to_string()));
        }
        (None, _) => match src {
            InboundSrc::Mem(v) => Body::Mem(v),
            InboundSrc::File(p, n) => Body::File(p, n),
        },
    };
    let image = if is_image {
        let bytes: std::borrow::Cow<[u8]> = match &body {
            Body::Mem(v) => std::borrow::Cow::Borrowed(v),
            Body::File(p, _) => std::borrow::Cow::Owned(std::fs::read(p).unwrap_or_default()),
        };
        match clipboard::decode_image(&bytes) {
            Ok(img) => Some(img),
            Err(e) => {
                dlog!("recv", "received image decode FAILED: {e}");
                if let Body::File(p, _) = &body {
                    let _ = std::fs::remove_file(p);
                }
                return Err(("permanent", format!("받은 이미지 디코딩 실패: {e}")));
            }
        }
    } else {
        None
    };
    Ok(Prepared { body, image })
}

impl Actor {
/// Apply an already-downloaded, already-decrypted blob clip (persist, push to
/// the clipboard, record history). Runs on the connection loop after the
/// off-loop `get_blob` + [`prepare_inbound`] complete.
fn apply_blob(&mut self, ev: ClipEvent, prep: Prepared) {
    {
        let emit: &dyn Emitter = &*self.emit;
        let state = &self.state;
        let hist = &self.state.hist;
        let downloads: &Path = &self.state.downloads;
        let Prepared { body, image } = prep;
        let _ = std::fs::create_dir_all(downloads);
        // idx 0 (path traversal / arbitrary file write): `ev.name` is an untrusted,
        // peer/server-controlled string. `Path::join` lets an absolute path replace
        // the base and `..` components traverse upward, so writing to
        // `downloads.join(ev.name)` verbatim is an arbitrary-file-write primitive
        // (e.g. "../../.bashrc" or "/home/u/.config/autostart/x.desktop"). Reduce to
        // a pure basename via file_name() (same sanitization the OUTBOUND side does,
        // see file_name() above), rejecting empty / "." / ".." and falling back to
        // the blob id. NOTE: a plain path.starts_with(downloads) guard is NOT enough
        // because Rust's Path does not normalize "..".
        //
        // A grouped clip may carry a relative path ("Folder/sub/a.txt", a copied
        // folder): every component is sanitised by safe_components() and the
        // folder is materialised once per group under a unique top-level name.
        let mut parts = safe_components(&ev.name);
        if parts.is_empty() {
            parts.push(ev.blob_id.trim_start_matches("sha256:").to_string());
        }
        // Prune finished groups (a group is one copy; members arrive within seconds).
        self.inbound_groups.retain(|_, g| g.at.elapsed() < Duration::from_secs(600));
        let (path, entry) = if parts.len() > 1 && !ev.group.is_empty() {
            let g = self.inbound_groups.entry(ev.group.clone()).or_insert_with(|| InboundGroup {
                at: Instant::now(), entries: Vec::new(), tops: HashMap::new(),
            });
            let top = g.tops.entry(parts[0].clone()).or_insert_with(|| unique_path(downloads, &parts[0])).clone();
            let mut p = top.clone();
            for c in &parts[1..] {
                p.push(c);
            }
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            (p, top)
        } else {
            // Never clobber an existing file of the same name in the user's Downloads
            // (a peer sending "report.pdf" silently overwrote the local one).
            let p = unique_path(downloads, parts.last().expect("non-empty"));
            (p.clone(), p)
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let written: std::io::Result<usize> = match body {
            Body::Mem(plain) => std::fs::write(&path, &plain).map(|_| plain.len()),
            Body::File(src, n) => {
                // Already decrypted on disk: move it into place (copy+remove if the
                // data dir and Downloads are on different filesystems).
                let r = std::fs::rename(&src, &path).or_else(|_| std::fs::copy(&src, &path).map(|_| ()));
                let _ = std::fs::remove_file(&src);
                r.map(|_| n as usize)
            }
        };
        // A failed write (disk full, unwritable Downloads) must not put a missing
        // or partial file on the clipboard and report the file as received.
        let len = match written {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                dlog!("recv", "saving received file FAILED path={}: {e}", path.to_string_lossy());
                emit.error(format!("받은 파일을 저장하지 못했습니다 ({}): {e}", path.to_string_lossy()));
                return;
            }
        };
        // Replayed offline backlog (server-marked): apply, but don't raise one
        // toast per stale clip.
        let quiet = ev.queued;
        if !ev.group.is_empty() {
            // One copy of several files / a folder: the clipboard holds ALL
            // members received so far, so Ctrl+V pastes the whole set.
            let e = entry.to_string_lossy().to_string();
            let g = self.inbound_groups.entry(ev.group.clone()).or_insert_with(|| InboundGroup {
                at: Instant::now(), entries: Vec::new(), tops: HashMap::new(),
            });
            let first = g.entries.is_empty();
            if !g.entries.contains(&e) {
                g.entries.push(e);
            }
            g.at = Instant::now();
            let entries = g.entries.clone();
            for e in &entries {
                remember(&mut self.recent_files, e.clone());
            }
            if let Err(err) = clipboard::set_files(&entries) {
                dlog!("recv", "apply file group to clipboard FAILED: {err}");
                emit.error(format!("받은 파일 묶음 클립보드 적용 실패: {err}"));
            } else {
                dlog!("recv", "applied file group to clipboard: {} entr(ies), latest {}", entries.len(), path.to_string_lossy());
            }
            if first && !quiet {
                let top = entry.file_name().and_then(|s| s.to_str()).unwrap_or(&name).to_string();
                emit.notify(&clip_origin_name(state, &ev.origin_device), &format!("📁 {top} 받는 중 (여러 파일)"));
            }
        } else if let Some(img) = image {
            remember(&mut self.recent_img, sha_hex(&img.rgba));
            let p = path.to_string_lossy().to_string();
            remember(&mut self.recent_files, p.clone());
            // Picture AND file (Windows): pastes into Paint/Office/chat as an image
            // and into Explorer as a file.
            if let Err(e) = clipboard::set_image_and_file(&img, &p) {
                dlog!("recv", "apply image to clipboard FAILED (RDP contention?): {e}");
                emit.error(format!("받은 이미지 클립보드 적용 실패(RDP 경합?): {e}"));
            } else {
                dlog!("recv", "applied image to clipboard: {name} ({len}B)");
            }
            if !quiet {
                emit.notify(&clip_origin_name(state, &ev.origin_device), &format!("🖼 {name} · {}", human(len)));
            }
        } else {
            // Put the received file on the clipboard so Ctrl+V pastes it. This
            // applies to on-demand transfers too: by the time apply_blob runs the
            // bytes are FULLY downloaded — on-demand only changed how the transfer
            // was brokered, and gating this on `!ev.on_demand` made every large
            // (> threshold) file from Android/desktop land silently in the
            // downloads folder with paste doing nothing (user-reported).
            let p = path.to_string_lossy().to_string();
            remember(&mut self.recent_files, p.clone());
            if let Err(e) = clipboard::set_files(&[p]) {
                dlog!("recv", "apply file to clipboard FAILED (RDP contention?): {e}");
                emit.error(format!("받은 파일 클립보드 적용 실패(RDP 경합?): {e}"));
            } else {
                dlog!("recv", "applied file to clipboard: {}", path.to_string_lossy());
            }
            if !quiet {
                emit.notify(&clip_origin_name(state, &ev.origin_device), &format!("📎 {name} · {}", human(len)));
            }
        }
        add_history(hist, &ev.ts, ev.kind(), &ev.origin_device, "in", &path.to_string_lossy(),
            ev.mime.first().map(|s| s.as_str()).unwrap_or(""), len as i64, &ev.blob_id, &name);
        emit.clip(serde_json::json!({"direction":"in","kind":ev.kind(),"name":name,"size":len,"path":path.to_string_lossy()}));
    }
}

/// Apply an inbound text/HTML clip (no network involved) — the tail of the old
/// `handle_incoming` text branch. Runs inline on the connection loop.
fn handle_incoming_text(&mut self, ev: ClipEvent) {
    let emit: &dyn Emitter = &*self.emit;
    let state = &self.state;
    let hist = &self.state.hist;
    let key = &self.key;
    let text = match (&ev.enc, key) {
        (Some(meta), Some((k, kid))) => {
            // idx 12 fix: if the sender's key_id is known and differs from ours,
            // this clip was encrypted with a DIFFERENT passphrase/group key.
            // GCM would just fail the tag and we'd show a generic "can't decrypt"
            // — instead give the precise, actionable diagnostic Android gives
            // (SyncService.kt) so a mismatched-passphrase misconfig is obvious.
            if !meta.key_id.is_empty() && &meta.key_id != kid {
                dlog!("recv", "no matching E2E key: sender kid={} local kid={}", meta.key_id, kid);
                emit.notify("CopySync", &format!("다른 암호로 암호화된 클립을 받았습니다 (keyId={})", meta.key_id));
                return;
            }
            use base64::{engine::general_purpose::STANDARD, Engine};
            let raw = match STANDARD.decode(&ev.inline_text) {
                Ok(r) => r,
                Err(e) => { dlog!("recv", "text base64 decode FAILED: {e}"); emit.error(format!("받은 텍스트 base64 디코딩 실패: {e}")); return; }
            };
            match e2e::open(k, &raw) {
                Ok(p) => String::from_utf8_lossy(&p).to_string(),
                Err(_) => {
                    dlog!("recv", "text decrypt FAILED (wrong passphrase / ciphertext)");
                    emit.notify("CopySync", "받은 텍스트를 복호화할 수 없습니다 (암호문?)");
                    return;
                }
            }
        }
        (Some(_), None) => {
            dlog!("recv", "text is encrypted but no E2E key set — cannot apply");
            emit.notify("CopySync", "암호화된 텍스트를 받았지만 암호문이 설정되지 않았습니다");
            return;
        }
        (None, _) => ev.inline_text.clone(),
    };
    // Optional rich-text (HTML) variant.
    let html: Option<String> = if ev.html.is_empty() {
        None
    } else {
        match (&ev.enc, key) {
            (Some(_), Some((k, _))) => {
                use base64::{engine::general_purpose::STANDARD, Engine};
                STANDARD
                    .decode(&ev.html)
                    .ok()
                    .and_then(|raw| e2e::open(k, &raw).ok())
                    .map(|p| String::from_utf8_lossy(&p).to_string())
            }
            (Some(_), None) => None,
            (None, _) => Some(ev.html.clone()),
        }
    };
    remember(&mut self.recent_text, sha_hex(text.as_bytes()));
    let mark = state.mark_sensitive.load(Ordering::Relaxed);
    let auto_clear = state.auto_clear_secs.load(Ordering::Relaxed);
    let applied = match &html {
        Some(h) => clipboard::set_html(h, &text),
        None if mark => clipboard::set_text_sensitive(&text),
        None => clipboard::set_text(&text),
    };
    if let Err(e) = applied {
        dlog!("recv", "apply text to clipboard FAILED (RDP contention?): {e}");
        emit.error(format!("받은 텍스트 클립보드 적용 실패(RDP 경합?): {e}"));
    } else {
        dlog!("recv", "applied text to clipboard: {} chars (html={}, mark_sensitive={})", text.chars().count(), html.is_some(), mark);
    }
    if auto_clear > 0 {
        schedule_clear_text(text.clone(), auto_clear);
    }
    let row = add_history(hist, &ev.ts, "text", &ev.origin_device, "in", &text, "text/plain", text.len() as i64, "", "");
    if privacy::classify(&text, &self.cfg.custom_regexes()).is_some() {
        // Received password-like clip: purge from local history after the TTL.
        schedule_purge(hist.clone(), row, self.cfg.sensitive_ttl_secs);
    }
    if !ev.queued {
        emit.notify(&clip_origin_name(state, &ev.origin_device), &preview(&text));
    }
    emit.clip(serde_json::json!({"direction":"in","kind":"text","text":text,"origin":ev.origin_device}));
}
}

/// Resolve a sender device-id to its friendly roster name for toast titles
/// (replaces the Tauri `show_toast` name lookup). Falls back to "다른 기기".
fn clip_origin_name(state: &EngineState, origin: &str) -> String {
    let r = state.roster.lock().unwrap_or_else(|e| e.into_inner());
    r.iter()
        .find(|d| d.id == origin)
        .map(|d| d.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "다른 기기".to_string())
}

fn human(n: usize) -> String {
    let units = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

#[allow(clippy::too_many_arguments)]
/// Record one history row. The row's `ts` is always the LOCAL time of the
/// send/receive in RFC3339 UTC: callers used to pass the clip's own `ts`, which
/// for inbound clips is the server's stamp in the server's zone, so a single list
/// mixed `…Z` and `…+09:00` strings that neither sort nor display consistently.
fn add_history(
    hist: &Arc<Mutex<History>>,
    _clip_ts: &str,
    kind: &str,
    origin: &str,
    dir: &str,
    preview: &str,
    mime: &str,
    size: i64,
    blob_id: &str,
    name: &str,
) -> i64 {
    let ts = protocol::now_ts();
    if let Ok(h) = hist.lock() {
        let id = h.add(&ts, kind, origin, dir, preview, mime, size, blob_id, name).unwrap_or(-1);
        // Bounded history: cheap (indexed) and keeps `search`'s full scan bounded.
        let _ = h.prune(HISTORY_MAX_ROWS);
        id
    } else {
        -1
    }
}

const HISTORY_MAX_ROWS: i64 = 2000;

#[cfg(test)]
mod paste_tests {
    use super::*;

    #[test]
    fn safe_components_strip_traversal_and_windows_specials() {
        assert_eq!(safe_components("Folder/sub/a.txt"), vec!["Folder", "sub", "a.txt"]);
        assert_eq!(safe_components("../../etc/passwd"), vec!["etc", "passwd"]);
        assert_eq!(safe_components("/abs\\..\\x"), vec!["abs", "x"]);
        assert_eq!(safe_components("C:/Windows/evil.dll"), vec!["C_", "Windows", "evil.dll"]);
        assert_eq!(safe_components("a:b?.txt"), vec!["a_b_.txt"]);
        assert_eq!(safe_components("trail. /x"), vec!["trail", "x"]);
        assert!(safe_components("./..//").is_empty());
    }

    #[test]
    fn expand_paths_walks_folders_with_relative_names() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("Proj");
        std::fs::create_dir_all(top.join("src/deep")).unwrap();
        std::fs::write(top.join("a.txt"), b"a").unwrap();
        std::fs::write(top.join("src/b.rs"), b"b").unwrap();
        std::fs::write(top.join("src/deep/c.md"), b"c").unwrap();
        let lone = d.path().join("lone.bin");
        std::fs::write(&lone, b"x").unwrap();
        let (got, trunc) = expand_paths(&[top.to_string_lossy().into(), lone.to_string_lossy().into()], 100);
        assert!(!trunc);
        let mut rels: Vec<&str> = got.iter().map(|(_, r)| r.as_str()).collect();
        rels.sort();
        assert_eq!(rels, vec!["Proj/a.txt", "Proj/src/b.rs", "Proj/src/deep/c.md", "lone.bin"]);
        let (cut, trunc) = expand_paths(&[top.to_string_lossy().into()], 2);
        assert!(trunc && cut.len() == 2);
    }

    #[test]
    fn offline_stash_drops_stale_and_keeps_newest_per_kind() {
        let mut st = OfflineStash::default();
        st.push(Cmd::LocalText { text: "old".into(), html: None });
        st.push(Cmd::LocalText { text: "new".into(), html: None });
        st.push(Cmd::SendText("ui".into()));
        let out = st.drain_aged(Duration::from_secs(3600));
        assert_eq!(out.len(), 2, "one text (newest) + one UI send");
        assert!(matches!(&out[0], Cmd::LocalText { text, .. } if text == "new"));
        st.push(Cmd::LocalText { text: "stale".into(), html: None });
        std::thread::sleep(Duration::from_millis(20));
        assert!(st.drain_aged(Duration::from_millis(10)).is_empty(), "older than the window → dropped");
    }
}

#[cfg(test)]
mod rdp_tests {
    use super::*;

    /// Captures `cliplog` lines so the suspend/resume transitions are observable.
    struct Capture(Mutex<Vec<String>>);
    impl Emitter for Capture {
        fn status(&self, _: &Status) {}
        fn clip(&self, _: serde_json::Value) {}
        fn roster(&self, _: &[RosterDevice]) {}
        fn reconnect(&self, _: String) {}
        fn error(&self, _: String) {}
        fn cliplog(&self, msg: String) {
            self.0.lock().unwrap().push(msg);
        }
        fn notify(&self, _: &str, _: &str) {}
    }

    /// The RDP-disconnect branch of the clipboard guard, driven through the real
    /// `poll_once` with the session state simulated (the WTS query itself is a
    /// one-line OS call; what matters is that a "disconnected" answer stops every
    /// read, is reported once, and reads resume once the session is back).
    #[test]
    fn disconnected_session_suspends_reads_once_and_resumes() {
        let _guard = RDP_TEST_LOCK.lock().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let cap = Arc::new(Capture(Mutex::new(Vec::new())));
        let emit: Arc<dyn Emitter> = cap.clone();
        let mut st = ClipState::new();

        clipboard::simulate_session_disconnected(Some(true));
        assert!(!poll_once(&tx, &emit, &mut st), "a blocked poll reads nothing");
        assert!(!poll_once(&tx, &emit, &mut st));
        assert!(!poll_once(&tx, &emit, &mut st));
        assert!(rx.try_recv().is_err(), "no clipboard command may be sent while disconnected");
        assert_eq!(st.blocked_reason.as_deref(), Some("세션 연결 끊김(RDP) — 클립보드 소유 앱이 렌더링할 수 없음"));
        {
            let logs = cap.0.lock().unwrap();
            let suspended: Vec<_> = logs.iter().filter(|l| l.contains("일시 중단") && l.contains("세션 연결 끊김")).collect();
            assert_eq!(suspended.len(), 1, "the suspension is reported exactly once, not per poll: {logs:?}");
        }

        // Session back: the next poll reports the resumption and reads again
        // (headless here, so the read itself may fail — the state machine is what
        // is under test).
        clipboard::simulate_session_disconnected(Some(false));
        let _ = poll_once(&tx, &emit, &mut st);
        assert!(st.blocked_reason.is_none());
        assert!(cap.0.lock().unwrap().iter().any(|l| l.contains("재개")), "resumption must be reported");
        clipboard::simulate_session_disconnected(None);
    }

    static RDP_TEST_LOCK: Mutex<()> = Mutex::new(());
}
