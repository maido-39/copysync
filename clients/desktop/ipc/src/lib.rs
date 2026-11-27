//! Shared IPC vocabulary between `copysync-agent` (the headless sync daemon) and
//! the GUI client. The wire format is deliberately trivial: one JSON value per
//! line over a per-user local socket (a named pipe on Windows, a filesystem
//! socket in a user-private directory elsewhere). The GUI sends [`Request`]
//! lines; the agent sends [`Outbound`] lines (replies + pushed events on the
//! same stream).

use interprocess::local_socket::Name;
use serde::{Deserialize, Serialize};

/// Per-user socket label so multiple logged-in users don't collide. Maps to
/// `\\.\pipe\<label>` on Windows. On Unix it is only the file NAME inside the
/// private socket directory (see [`socket_path`]) — the username is a
/// collision-avoidance label, never an access control.
pub fn socket_label() -> String {
    let who = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "default".into());
    format!("copysync-{who}.sock")
}

/// Unix: the socket lives on the filesystem so directory permissions gate it.
/// Abstract-namespace sockets have NO permissions — any local user could call
/// `GetHistory`/`SendText`/`Pair` on the agent. `$XDG_RUNTIME_DIR` is created
/// mode 0700 by logind; the temp-dir fallback is made 0700 by
/// [`prepare_socket_dir`], which also refuses a directory owned by someone else.
#[cfg(unix)]
pub fn socket_dir() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| {
            let uid = unsafe { libc::geteuid() };
            std::env::temp_dir().join(format!("copysync-{uid}"))
        });
    base.join("copysync")
}

#[cfg(unix)]
pub fn socket_path() -> std::path::PathBuf {
    socket_dir().join("agent.sock")
}

/// Create the private socket directory (0700) and verify it is ours. Called by
/// the agent before binding; a pre-existing directory owned by another uid is
/// rejected rather than used (a squatted `/tmp` path would let that user read
/// our socket).
#[cfg(unix)]
pub fn prepare_socket_dir() -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = socket_dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let meta = std::fs::metadata(&dir)?;
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is owned by uid {}, not us ({me})", dir.display(), meta.uid()),
        ));
    }
    Ok(())
}

/// The platform socket name both sides bind/connect to.
pub fn socket_name() -> std::io::Result<Name<'static>> {
    #[cfg(windows)]
    {
        use interprocess::local_socket::ToNsName as _;
        socket_label().to_ns_name::<interprocess::local_socket::GenericNamespaced>()
    }
    #[cfg(not(windows))]
    {
        use interprocess::local_socket::ToFsName as _;
        socket_path().to_fs_name::<interprocess::local_socket::GenericFilePath>()
    }
}

/// Human-readable socket location for logs.
pub fn socket_display() -> String {
    #[cfg(windows)]
    {
        socket_label()
    }
    #[cfg(not(windows))]
    {
        socket_path().display().to_string()
    }
}

/// Live connection/sync state, mirroring the old Tauri `status` event.
///
/// The trailing settings mirror (`privacy_filter`/`mark_sensitive`/`auto_clear_secs`)
/// lets the GUI seed its 설정 controls from the agent's REAL engine state instead of
/// hardcoded defaults; all are `#[serde(default)]` so an older agent that doesn't
/// send them still deserializes cleanly (they fall back to type defaults).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    /// Whether a device pairing exists (drives first-run onboarding on 연결).
    #[serde(default)]
    pub paired: bool,
    pub connected: bool,
    pub reconnecting: bool,
    pub server: String,
    pub device: String,
    pub e2e: bool,
    pub pool: String,
    pub pools: Vec<String>,
    /// Real engine value of `exclude_sensitive` (민감 클립 동기화 제외).
    #[serde(default)]
    pub privacy_filter: bool,
    /// Real engine value of `mark_received_sensitive` (받은 항목 민감 표시).
    #[serde(default)]
    pub mark_sensitive: bool,
    /// Real engine value of `auto_clear_secs` (자동 지우기).
    #[serde(default)]
    pub auto_clear_secs: u64,
    /// Real config value of `telemetry` (서버로 동작 로그 전송). Default ON.
    #[serde(default = "default_true")]
    pub telemetry: bool,
}

fn default_true() -> bool {
    true
}

/// One history row for the GUI's 기록 list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistRow {
    pub ts: String,
    pub kind: String,      // text | image | file
    pub direction: String, // in | out
    pub origin: String,
    pub preview: String,
    pub size: i64,
}

/// A clip event surfaced to the UI (drives toasts + the live feed). The trailing
/// fields are optional so the GUI has enough to render a rich feed entry without
/// the agent always populating them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipInfo {
    pub direction: String,
    pub kind: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub sensitive: Option<String>,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub on_demand: Option<bool>,
}

/// One roster device (mirrors the engine's `RosterDevice`) surfaced to the GUI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RosterDevice {
    pub id: String,
    pub name: String,
    pub online: bool,
}

/// A CopySync server found on the LAN via mDNS discovery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FoundServer {
    pub name: String,
    pub url: String,
}

/// GUI → agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Request {
    GetStatus,
    GetHistory { query: Option<String> },
    GetRoster,
    SendText { text: String },
    SendFile { path: String },
    SetPool { pool: String },
    SetTargets { ids: Vec<String> },
    SetPrivacyFilter { on: bool },
    SetAutoClear { secs: u64 },
    SetMarkSensitive { on: bool },
    SetTelemetry { on: bool },
    DiscoverServers,
    Pair {
        server: String,
        otp: String,
        name: String,
        pin: String,
        /// Empty `pin` ⇒ SPAKE2 pairing (the code authenticates the server);
        /// otherwise the claim runs over a connection pinned to this SPKI pin.
        e2e_pass: String,
    },
    Reconnect,
    /// Ask the agent to push [`Event`]s on this connection from now on.
    Subscribe,
    /// Ask the agent to stop the engine and terminate its own process. Sent by
    /// the GUI's tray "종료" before it exits itself, so nothing lingers. The agent
    /// best-effort replies [`Response::Ok`] then `process::exit(0)`s.
    Shutdown,
}

/// agent → GUI: a direct reply to a [`Request`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Response {
    Status(Status),
    History(Vec<HistRow>),
    Roster(Vec<RosterDevice>),
    Found(Vec<FoundServer>),
    Paired(Status),
    Ok,
    Error { message: String },
}

/// agent → GUI: an unsolicited push to subscribed clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Event {
    Status(Status),
    Clip(ClipInfo),
    Roster(Vec<RosterDevice>),
    Error { message: String },
    Reconnect { info: String },
    Notify { title: String, body: String },
    Cliplog { msg: String },
    /// The agent installed a new release (its own and the GUI's executables)
    /// and is restarting; a running GUI should relaunch to pick it up.
    Updated { version: String },
}

/// Everything the agent writes to a client, tagged so replies and pushed events
/// are distinguishable on a single duplex stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "msg", rename_all = "snake_case")]
pub enum Outbound {
    Reply(Response),
    Event(Event),
}

impl Outbound {
    /// Serialize as a single newline-terminated line.
    pub fn to_line(&self) -> String {
        let mut s = serde_json::to_string(self).unwrap_or_else(|_| "{}".into());
        s.push('\n');
        s
    }
}

/// Start this program again (same arguments) after a short delay — so the
/// single-instance lock / IPC endpoint is free by then — and exit now.
pub fn relaunch_and_exit() -> ! {
    let exe = std::env::current_exe().unwrap_or_default();
    // Linux: once the running binary was replaced (the self-update renames the new
    // one over it), /proc/self/exe reads "<path> (deleted)" — relaunch the PATH,
    // which now holds the new build.
    let exe = exe
        .to_str()
        .and_then(|s| s.strip_suffix(" (deleted)"))
        .map(std::path::PathBuf::from)
        .unwrap_or(exe);
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let quoted: Vec<String> = std::iter::once(exe.to_string_lossy().into_owned())
            .chain(args)
            .map(|a| format!("\"{}\"", a.replace('"', "")))
            .collect();
        // `ping` as a sleep: `timeout` refuses to run without a console.
        let _ = std::process::Command::new("cmd.exe")
            .raw_arg(format!("/C ping -n 3 127.0.0.1 >NUL & start \"\" {}", quoted.join(" ")))
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 2; exec \"$0\" \"$@\"")
            .arg(&exe)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    std::process::exit(0)
}

