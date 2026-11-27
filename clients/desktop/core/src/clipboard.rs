//! OS clipboard access via `arboard` (text + images). Requires a display at
//! runtime (X11/Wayland), so it is never touched by the headless tests.

use anyhow::Result;

/// An RGBA image lifted from / pushed to the clipboard.
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Bounded, SLEEPING open-retry around every clipboard operation.
///
/// Why this exists: on Windows `arboard::Clipboard::new()` is a no-op — the real
/// `OpenClipboard` happens inside each `get_*`/`set_*`, where arboard retries only
/// 5×5ms (~25ms) before surfacing `Error::ClipboardOccupied`. And
/// `clipboard_win::Clipboard::new_attempts(n)` retries with `Sleep(0)` (a yield,
/// microseconds). Neither covers an RDP session, where `rdpclip` holds the
/// clipboard for tens of milliseconds while it relays a copy across the channel,
/// nor a clipboard-sensitive app still finishing its write. So every call here
/// retries the *operation* on "occupied" with a growing sleep — 40,80,120,160ms
/// (~400ms) — and logs the final failure so a lost copy is observable.
const OPEN_ATTEMPTS: u32 = 5;
const OPEN_BACKOFF: std::time::Duration = std::time::Duration::from_millis(40);

/// Run `op` against a freshly-created arboard handle, retrying while the OS
/// clipboard is occupied. Any other error (no such content, conversion) is final
/// for this generation and returned immediately — retrying would only add
/// contention.
fn with_clipboard<T>(
    what: &str,
    mut op: impl FnMut(&mut arboard::Clipboard) -> std::result::Result<T, arboard::Error>,
) -> Result<T> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match arboard::Clipboard::new().and_then(|mut c| op(&mut c)) {
            Ok(v) => {
                if attempt > 1 {
                    crate::engine::debug_log(
                        "clipboard",
                        &format!("{what}: succeeded on attempt {attempt}/{OPEN_ATTEMPTS}"),
                    );
                }
                return Ok(v);
            }
            Err(arboard::Error::ClipboardOccupied) if attempt < OPEN_ATTEMPTS => {
                std::thread::sleep(OPEN_BACKOFF * attempt);
            }
            Err(e @ arboard::Error::ClipboardOccupied) => {
                crate::engine::debug_log(
                    "clipboard",
                    &format!("{what}: clipboard still busy after {OPEN_ATTEMPTS} attempts: {e}"),
                );
                return Err(anyhow::anyhow!("{what}: clipboard busy: {e}"));
            }
            Err(e) => return Err(anyhow::anyhow!("{what}: {e}")),
        }
    }
}

/// Same retry policy for direct `clipboard_win` opens (formats arboard can't do).
#[cfg(windows)]
fn open_win(what: &str) -> Result<clipboard_win::Clipboard> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match clipboard_win::Clipboard::new_attempts(1) {
            Ok(c) => return Ok(c),
            Err(_) if attempt < OPEN_ATTEMPTS => std::thread::sleep(OPEN_BACKOFF * attempt),
            Err(e) => {
                crate::engine::debug_log(
                    "clipboard",
                    &format!("{what}: open FAILED after {OPEN_ATTEMPTS} attempts: {e}"),
                );
                return Err(anyhow::anyhow!("open clipboard for {what}: {e}"));
            }
        }
    }
}

/// Number of formats currently on the clipboard (no open needed). `Some(0)` means
/// the clipboard is genuinely empty — a generation with nothing to read, as
/// opposed to one we could not read because it was locked.
#[cfg(windows)]
pub fn format_count() -> Option<usize> {
    clipboard_win::raw::count_formats()
}
#[cfg(not(windows))]
pub fn format_count() -> Option<usize> {
    None
}

// Standard Win32 clipboard format ids (stable ABI). Used with the no-open
// `IsClipboardFormatAvailable` probe so we never open the clipboard just to learn
// a format is absent — opening contends with the RDP redirector (`rdpclip`) and
// with the app that owns the clipboard, which is the #1 cause of copies being
// dropped across an RDP boundary or in clipboard-sensitive apps.
#[cfg(windows)]
mod cf {
    pub const CF_TEXT: u32 = 1;
    pub const CF_DIB: u32 = 8;
    pub const CF_UNICODETEXT: u32 = 13;
    pub const CF_DIBV5: u32 = 17;
}

/// Is a text format advertised on the clipboard? A pure format probe — does NOT
/// open the clipboard and does NOT force a delayed-render. Always true off Windows
/// (there the read path polls content directly every tick).
#[cfg(windows)]
fn text_available() -> bool {
    use clipboard_win::raw::is_format_avail;
    is_format_avail(cf::CF_UNICODETEXT) || is_format_avail(cf::CF_TEXT)
}

/// Is a bitmap/image format advertised? Same no-open, no-render semantics.
#[cfg(windows)]
fn image_available() -> bool {
    use clipboard_win::raw::is_format_avail;
    is_format_avail(cf::CF_DIBV5) || is_format_avail(cf::CF_DIB)
}

pub fn get_text() -> Result<String> {
    // Windows: if no text format is advertised, report "not available" WITHOUT
    // opening the clipboard. arboard would also return an error here — but only
    // AFTER opening, which needlessly contends with rdpclip / the owning app on
    // every non-text copy. The caller (clipboard_loop) treats this Err exactly as
    // it treats arboard's ContentNotAvailable, so behavior is unchanged.
    #[cfg(windows)]
    if !text_available() {
        anyhow::bail!("no text format on clipboard");
    }
    with_clipboard("get_text", |c| c.get_text())
}

pub fn set_text(s: &str) -> Result<()> {
    with_clipboard("set_text", |c| c.set_text(s.to_string()))
}

/// Empty the OS clipboard (used by the auto-clear timer after receiving a clip).
pub fn clear() -> Result<()> {
    with_clipboard("clear", |c| c.clear())
}

/// Set clipboard text and, on Windows, tag it so Clipboard History (Win+V) and
/// the cloud clipboard skip it — for received clips the user chose to treat as
/// sensitive. Off Windows this is just a plain text set.
#[cfg(windows)]
pub fn set_text_sensitive(s: &str) -> Result<()> {
    use clipboard_win::raw;
    let _clip = open_win("set_text_sensitive")?;
    raw::empty().map_err(|e| anyhow::anyhow!("empty clipboard: {e}"))?;
    raw::set_string(s).map_err(|e| anyhow::anyhow!("set text: {e}"))?;
    // The mere presence of this format tells clipboard managers to skip the clip.
    if let Some(f) = raw::register_format("ExcludeClipboardContentFromMonitorProcessing") {
        let _ = raw::set_without_clear(f.get(), &[0u8; 4]);
    }
    // DWORD 0 = opt out of the local history and the cloud clipboard.
    for name in ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
        if let Some(f) = raw::register_format(name) {
            let _ = raw::set_without_clear(f.get(), &0u32.to_ne_bytes());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_text_sensitive(s: &str) -> Result<()> {
    set_text(s)
}

pub fn get_image() -> Result<Image> {
    // Windows: skip the clipboard open entirely when no bitmap format is present
    // (the common case on every text/file copy). Besides cutting rdpclip/app
    // contention, this avoids calling GetClipboardData(CF_DIB) when there is no
    // image — which for a delayed-render owner would force an unnecessary (and on
    // RDP, slow) render. Same Err the loop already handles, minus the open.
    #[cfg(windows)]
    if !image_available() {
        anyhow::bail!("no image format on clipboard");
    }
    let img = with_clipboard("get_image", |c| c.get_image())?;
    Ok(Image {
        width: img.width,
        height: img.height,
        rgba: img.bytes.into_owned(),
    })
}

/// File paths on the clipboard (Windows Explorer "copy file" = CF_HDROP). Returns
/// None on non-Windows, or when the clipboard holds no file list.
#[cfg(windows)]
pub fn get_files() -> Option<Vec<String>> {
    // Fast path: if there is no CF_HDROP file list on the clipboard at all (the
    // overwhelmingly common case — every plain-text or image copy), bail out
    // immediately. `IsClipboardFormatAvailable` does not open the clipboard, so
    // it returns instantly and never contends. Without this guard the retry loop
    // below could not tell "no file list present" (a permanent miss) from
    // "clipboard transiently locked", and would burn all OPEN_ATTEMPTS × backoff
    // (~160ms) on every text/image copy before returning None.
    if !clipboard_win::raw::is_format_avail(clipboard_win::formats::CF_HDROP) {
        return None;
    }
    // A file list IS present — only now do the bounded open-retry, since
    // clipboard_win::get_clipboard opens the clipboard, which can be transiently
    // locked by another app / the RDP redirector.
    let mut files: Option<Vec<String>> = None;
    for attempt in 1..=OPEN_ATTEMPTS {
        match clipboard_win::get_clipboard::<Vec<String>, _>(clipboard_win::formats::FileList) {
            Ok(f) => { files = Some(f); break; }
            Err(e) => {
                if attempt < OPEN_ATTEMPTS {
                    std::thread::sleep(OPEN_BACKOFF * attempt);
                } else {
                    crate::engine::debug_log(
                        "clipboard",
                        &format!("get_files: clipboard read FAILED after {OPEN_ATTEMPTS} attempts: {e}"),
                    );
                }
            }
        }
    }
    let files = files?;
    if files.is_empty() {
        None
    } else {
        Some(files)
    }
}

/// Linux (`text/uri-list` / GNOME/KDE copied-files) and macOS file copies, via
/// arboard's file-list support.
#[cfg(not(windows))]
pub fn get_files() -> Option<Vec<String>> {
    let files = with_clipboard("get_files", |c| c.get().file_list()).ok()?;
    let v: Vec<String> = files.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Clipboard change counter (Windows `GetClipboardSequenceNumber`); None elsewhere.
/// The watcher uses it to avoid re-opening an unchanged clipboard — on RDP/remote
/// sessions, repeatedly opening the clipboard contends with the redirector
/// (`rdpclip`) and drops copies.
#[cfg(windows)]
pub fn seq_num() -> Option<u32> {
    clipboard_win::raw::seq_num().map(|n| n.get())
}
#[cfg(not(windows))]
pub fn seq_num() -> Option<u32> {
    None
}

/// Names of the clipboard formats currently present (diagnostics) — e.g. spotting
/// that an RDP file copy offers `FileGroupDescriptorW`/`FileContents` instead of
/// `CF_HDROP`. Empty off Windows.
#[cfg(windows)]
pub fn list_formats() -> Vec<String> {
    let _clip = match open_win("list_formats") {
        Ok(c) => c,
        Err(_) => return vec!["<clipboard busy>".to_string()],
    };
    clipboard_win::raw::EnumFormats::new()
        .map(|f| clipboard_win::raw::format_name_big(f).unwrap_or_else(|| format!("#{f}")))
        .collect()
}
#[cfg(not(windows))]
pub fn list_formats() -> Vec<String> {
    Vec::new()
}

/// File names offered as virtual/streamed clipboard files (RDP, Outlook, archives)
/// via `CFSTR_FILEDESCRIPTORW` — which the `CF_HDROP`-based [`get_files`] cannot
/// see. Returns just the names; the bytes are streamed separately (via
/// `CFSTR_FILECONTENTS`) and are not pulled yet. None off Windows / when absent.
#[cfg(windows)]
pub fn get_virtual_file_names() -> Option<Vec<String>> {
    use clipboard_win::raw;
    let fmt = raw::register_format("FileGroupDescriptorW")?.get();
    // Probe WITHOUT opening: on every ordinary copy this format is absent, and an
    // open here would only add contention with rdpclip / the owning app.
    if !raw::is_format_avail(fmt) {
        return None;
    }
    let _clip = open_win("get_virtual_file_names").ok()?;
    let mut buf = Vec::new();
    raw::get_vec(fmt, &mut buf).ok()?;
    if buf.len() < 4 {
        return None;
    }
    // FILEGROUPDESCRIPTORW = u32 count, then count * FILEDESCRIPTORW (592 bytes
    // each; cFileName is 260 WCHARs at offset 72).
    let count = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    const DESC: usize = 592;
    const NAME_OFF: usize = 72;
    let mut names = Vec::new();
    for i in 0..count.min(64) {
        let base = 4 + i * DESC + NAME_OFF;
        let mut wide = Vec::new();
        let mut j = base;
        while j + 1 < buf.len() && (j - base) < 260 * 2 {
            let c = u16::from_le_bytes([buf[j], buf[j + 1]]);
            if c == 0 {
                break;
            }
            wide.push(c);
            j += 2;
        }
        if !wide.is_empty() {
            names.push(String::from_utf16_lossy(&wide));
        }
    }
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}
#[cfg(not(windows))]
pub fn get_virtual_file_names() -> Option<Vec<String>> {
    None
}

/// Put file paths on the clipboard (Windows Explorer paste = CF_HDROP), so a
/// received file is immediately pasteable. No-op off Windows.
#[cfg(windows)]
pub fn set_files(paths: &[String]) -> Result<()> {
    let _clip = open_win("set_files")?;
    clipboard_win::raw::empty().map_err(|e| anyhow::anyhow!("empty clipboard: {e}"))?;
    clipboard_win::raw::set_file_list(paths).map_err(|e| anyhow::anyhow!("set CF_HDROP: {e}"))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn set_files(paths: &[String]) -> Result<()> {
    with_clipboard("set_files", |c| c.set().file_list(paths))
}

/// Put a received image on the clipboard as BOTH a picture and a file, so it
/// pastes natively everywhere: Paint/Office/chat apps take the PNG/bitmap,
/// Explorer takes the file (CF_HDROP). Windows only — elsewhere one clipboard
/// owner can't offer both through arboard, so the picture wins.
#[cfg(windows)]
pub fn set_image_and_file(img: &Image, file: &str) -> Result<()> {
    use clipboard_win::raw;
    let png = encode_png(img)?;
    // CF_BITMAP from a 24-bit BMP (Windows synthesises CF_DIB/CF_DIBV5 from it);
    // the PNG format above it keeps the alpha channel for apps that read PNG.
    let rgb = image::DynamicImage::ImageRgba8(
        image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.rgba.clone())
            .ok_or_else(|| anyhow::anyhow!("image dimensions do not match buffer"))?,
    )
    .to_rgb8();
    let mut bmp = std::io::Cursor::new(Vec::new());
    rgb.write_to(&mut bmp, image::ImageFormat::Bmp)?;
    let _clip = open_win("set_image_and_file")?;
    raw::empty().map_err(|e| anyhow::anyhow!("empty clipboard: {e}"))?;
    if let Some(f) = raw::register_format("PNG") {
        raw::set_without_clear(f.get(), &png).map_err(|e| anyhow::anyhow!("set PNG: {e}"))?;
    }
    raw::set_bitmap(&bmp.into_inner()).map_err(|e| anyhow::anyhow!("set CF_BITMAP: {e}"))?;
    raw::set_file_list(&[file]).map_err(|e| anyhow::anyhow!("set CF_HDROP: {e}"))?;
    Ok(())
}
#[cfg(not(windows))]
pub fn set_image_and_file(img: &Image, _file: &str) -> Result<()> {
    set_image(img)
}

pub fn set_image(img: &Image) -> Result<()> {
    with_clipboard("set_image", |c| {
        c.set_image(arboard::ImageData {
            width: img.width,
            height: img.height,
            bytes: std::borrow::Cow::Borrowed(&img.rgba),
        })
    })
}

/// Read the clipboard's rich-text (HTML) representation, if any.
pub fn get_html() -> Result<String> {
    // Windows: most text copies (Notepad, terminals, code editors) carry NO "HTML
    // Format", so probe for it before opening. Saves the second clipboard open on
    // every plain-text copy — again reducing rdpclip/app contention.
    #[cfg(windows)]
    {
        let avail = clipboard_win::raw::register_format("HTML Format")
            .map(|f| clipboard_win::raw::is_format_avail(f.get()))
            .unwrap_or(false);
        if !avail {
            anyhow::bail!("no HTML format on clipboard");
        }
    }
    with_clipboard("get_html", |c| c.get().html())
}

/// Set both an HTML representation and a plain-text fallback (`alt`).
pub fn set_html(html: &str, alt: &str) -> Result<()> {
    with_clipboard("set_html", |c| c.set_html(html.to_string(), Some(alt.to_string())))
}

// ---------------------------------------------------------------------------
// Why reads can wedge the WHOLE machine's clipboard, and the guards against it.
//
// `GetClipboardData` on a delayed-rendered format sends `WM_RENDERFORMAT` to the
// clipboard OWNER with a plain synchronous `SendMessage` — no timeout. If the
// owner cannot answer, the call never returns, and because it runs inside our
// `OpenClipboard`, every other application's copy/paste fails until it does.
// The textbook case is an RDP session: the owner is `rdpclip.exe`, which renders
// by fetching from the RDP client over the virtual channel; once the session is
// disconnected (user walked away, network dropped) that channel is dead and the
// render blocks indefinitely. Left running overnight this is exactly "the
// clipboard died and the app hung". Nothing can release the clipboard from
// another thread, so the defence is to NOT issue the read in the conditions
// where it would wedge, and to run reads on a thread the message pump never
// waits on (see engine::GuardedReader).
#[cfg(windows)]
mod winguard {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        pub fn GetClipboardOwner() -> *mut c_void;
        pub fn IsHungAppWindow(hwnd: *mut c_void) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetCurrentProcessId() -> u32;
        pub fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        pub fn QueryFullProcessImageNameW(h: *mut c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        pub fn CloseHandle(h: *mut c_void) -> i32;
    }
    #[link(name = "wtsapi32")]
    extern "system" {
        pub fn WTSQuerySessionInformationW(server: *mut c_void, session: u32, class: u32, buf: *mut *mut c_void, len: *mut u32) -> i32;
        pub fn WTSFreeMemory(p: *mut c_void);
    }
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const WTS_CURRENT_SESSION: u32 = 0xFFFF_FFFF;
    pub const WTS_CONNECT_STATE: u32 = 8; // WTSConnectState
    pub const WTS_DISCONNECTED: u32 = 4; // WTSDisconnected
}

/// Test / field-diagnostic override for [`session_disconnected`]: 0 = ask the
/// OS, 1 = report "disconnected", 2 = report "connected". Set by
/// [`simulate_session_disconnected`] (tests) or the environment variable
/// `COPYSYNC_SIMULATE_RDP_DISCONNECT=1` (a dry run of the suspension path on any
/// machine, no RDP needed: the engine must log `reads SUSPENDED` and stop
/// touching the clipboard until the variable is cleared / the process restarts).
static SESSION_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Force the session state seen by [`session_disconnected`] (`None` = real OS query).
pub fn simulate_session_disconnected(state: Option<bool>) {
    use std::sync::atomic::Ordering;
    SESSION_OVERRIDE.store(match state { None => 0, Some(true) => 1, Some(false) => 2 }, Ordering::SeqCst);
}

fn session_override() -> Option<bool> {
    use std::sync::atomic::Ordering;
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match SESSION_OVERRIDE.load(Ordering::SeqCst) {
        1 => Some(true),
        2 => Some(false),
        _ => {
            if *ENV.get_or_init(|| std::env::var("COPYSYNC_SIMULATE_RDP_DISCONNECT").map(|v| v == "1").unwrap_or(false)) {
                Some(true)
            } else {
                None
            }
        }
    }
}

/// Is this interactive session currently DISCONNECTED (an RDP session whose
/// client went away)? Nobody is copying, and the RDP clipboard owner cannot
/// render — reading now is the classic way to wedge the clipboard. `false` on a
/// console session / when the query fails.
#[cfg(windows)]
pub fn session_disconnected() -> bool {
    use winguard::*;
    if let Some(forced) = session_override() {
        return forced;
    }
    // Session 0 (services, SSH shells, scheduled tasks without /IT) is reported
    // by WTS as "disconnected" permanently — verified on Windows 10 19045. It has
    // no RDP clipboard redirector, so the hang this guard prevents cannot occur
    // there; without this exception an agent started from such a context would
    // never read the clipboard at all. Only interactive sessions (id ≥ 1) count.
    let mut sid: u32 = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) } != 0 && sid == 0 {
        return false;
    }
    let mut buf: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    let ok = unsafe { WTSQuerySessionInformationW(std::ptr::null_mut(), WTS_CURRENT_SESSION, WTS_CONNECT_STATE, &mut buf, &mut len) };
    if ok == 0 || buf.is_null() || (len as usize) < std::mem::size_of::<u32>() {
        return false;
    }
    let state = unsafe { *(buf as *const u32) };
    unsafe { WTSFreeMemory(buf) };
    state == WTS_DISCONNECTED
}
#[cfg(not(windows))]
pub fn session_disconnected() -> bool {
    session_override().unwrap_or(false)
}

/// Executable name of the clipboard owner's process, for diagnostics.
#[cfg(windows)]
pub fn owner_name() -> Option<String> {
    use winguard::*;
    let hwnd = unsafe { GetClipboardOwner() };
    if hwnd.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == 0 {
        return None;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return Some(format!("pid {pid}"));
    }
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) };
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return Some(format!("pid {pid}"));
    }
    let full = String::from_utf16_lossy(&buf[..n as usize]);
    Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
}
#[cfg(not(windows))]
pub fn owner_name() -> Option<String> {
    None
}

/// Why a read must NOT be attempted right now, or `None` if it is safe enough.
/// (A hung owner is detected only after it has stopped pumping messages for
/// ~5s, so the first read into a freshly-wedged owner can still block — that is
/// what the guarded reader thread is for.)
#[cfg(windows)]
pub fn read_blocked() -> Option<String> {
    use winguard::*;
    if session_disconnected() {
        return Some("세션 연결 끊김(RDP) — 클립보드 소유 앱이 렌더링할 수 없음".to_string());
    }
    let hwnd = unsafe { GetClipboardOwner() };
    if !hwnd.is_null() && unsafe { IsHungAppWindow(hwnd) } != 0 {
        return Some(format!(
            "클립보드 소유 앱({})이 응답하지 않음",
            owner_name().unwrap_or_else(|| "알 수 없음".into())
        ));
    }
    None
}
#[cfg(not(windows))]
pub fn read_blocked() -> Option<String> {
    // Only the (simulated) session state applies off Windows; the hung-owner
    // probe is a Win32 concept.
    if session_disconnected() {
        return Some("세션 연결 끊김(RDP) — 클립보드 소유 앱이 렌더링할 수 없음".to_string());
    }
    None
}

/// Encode a raw RGBA clipboard image to PNG bytes (for the blob channel).
/// Pure CPU — no display needed, so it is unit-testable headlessly.
pub fn encode_png(img: &Image) -> Result<Vec<u8>> {
    let buf = image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.rgba.clone())
        .ok_or_else(|| anyhow::anyhow!("image dimensions do not match buffer"))?;
    let mut out = std::io::Cursor::new(Vec::new());
    buf.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// Decode PNG/JPEG/GIF/WebP/BMP bytes to a raw RGBA clipboard image.
pub fn decode_image(bytes: &[u8]) -> Result<Image> {
    let img = image::load_from_memory(bytes)?.to_rgba8();
    let (width, height) = (img.width() as usize, img.height() as usize);
    Ok(Image {
        width,
        height,
        rgba: img.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    /// The real WTS session query (no override): on a console / active RDP /
    /// Wine session it must answer "connected", and in session 0 (an SSH shell
    /// or a service — WTS reports that one as permanently disconnected) the
    /// guard must still stay quiet. Verified on Windows 10 19045 over SSH
    /// (session 0) and inside the RDP session, plus Wine.
    #[cfg(windows)]
    #[test]
    fn wts_session_query_reports_connected_on_console() {
        super::simulate_session_disconnected(None);
        assert!(!super::session_disconnected());
        let blocked = super::read_blocked();
        assert!(blocked.is_none(), "unexpected block reason: {blocked:?}");
    }

    use super::*;

    #[test]
    fn png_roundtrip() {
        let img = Image {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, // red, green
                0, 0, 255, 255, 255, 255, 0, 255, // blue, yellow
            ],
        };
        let png = encode_png(&img).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        let back = decode_image(&png).unwrap();
        assert_eq!((back.width, back.height), (2, 2));
        assert_eq!(back.rgba, img.rgba);
    }
}
