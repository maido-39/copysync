//! Windows-only reproduction of the "long uptime → clipboard death" failure
//! (docs/REVIEW-2026-09-11.md, 근본 원인 절): a clipboard owner that registered
//! a DELAYED-RENDER format and then stops pumping messages (rdpclip.exe in a
//! disconnected RDP session). Any `GetClipboardData` on that format sends
//! `WM_RENDERFORMAT` synchronously and never returns — with the clipboard held
//! open by the reader, every app's copy/paste dies.
//!
//! This test plays the hung owner itself and checks the two things the engine
//! relies on:
//!  1. `clipboard::read_blocked()` reports the hung owner (with its process
//!     name) once Windows flags the window as not responding (~5 s), so the
//!     engine refuses to read instead of wedging;
//!  2. a read that does go ahead blocks indefinitely on a worker thread — which
//!     is exactly why reads run on the guarded reader thread and never on the
//!     message pump.
//!
//! Run on a Windows host:  cargo test -p copysync-core --test win_hung_owner
//! (It cannot run on Linux/macOS; the RDP disconnect branch additionally needs a
//! real RDP session — see TESTING.md.)
#![cfg(windows)]

use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(wc: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex: u32, class: *const u16, name: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32,
        parent: *mut c_void, menu: *mut c_void, inst: *mut c_void, param: *mut c_void,
    ) -> *mut c_void;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize;
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, h: *mut c_void) -> *mut c_void;
    fn CloseClipboard() -> i32;
    fn PeekMessageW(msg: *mut [u8; 48], hwnd: *mut c_void, min: u32, max: u32, remove: u32) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
}

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
    cls_extra: i32,
    wnd_extra: i32,
    instance: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
}

const CF_UNICODETEXT: u32 = 13;

unsafe extern "system" fn wnd_proc(hwnd: *mut c_void, msg: u32, wp: usize, lp: isize) -> isize {
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Become the clipboard owner with a delayed-render CF_UNICODETEXT, then stop
/// pumping messages forever (the thread parks). Returns once the clipboard is set.
fn spawn_hung_owner() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        let class = wide("CopySyncHungOwnerTest");
        let wc = WndClassW {
            style: 0,
            wnd_proc,
            cls_extra: 0,
            wnd_extra: 0,
            instance: GetModuleHandleW(std::ptr::null()),
            icon: std::ptr::null_mut(),
            cursor: std::ptr::null_mut(),
            background: std::ptr::null_mut(),
            menu_name: std::ptr::null(),
            class_name: class.as_ptr(),
        };
        assert!(RegisterClassW(&wc) != 0, "RegisterClassW");
        let hwnd = CreateWindowExW(
            0, class.as_ptr(), wide("owner").as_ptr(), 0, 0, 0, 0, 0,
            std::ptr::null_mut(), std::ptr::null_mut(), wc.instance, std::ptr::null_mut(),
        );
        assert!(!hwnd.is_null(), "CreateWindowExW");
        // Drain creation messages so the window is fully set up, then own the
        // clipboard with a format we promise to render later — and never do.
        let mut m = [0u8; 48];
        while PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, 1) != 0 {}
        assert!(OpenClipboard(hwnd) != 0, "OpenClipboard(owner)");
        EmptyClipboard();
        SetClipboardData(CF_UNICODETEXT, std::ptr::null_mut()); // delayed render
        CloseClipboard();
        let _ = tx.send(());
        // The "disconnected rdpclip": alive, owns the clipboard, never pumps.
        loop {
            std::thread::park();
        }
    });
    rx
}

#[test]
fn hung_delayed_render_owner_is_detected_and_reads_block_off_the_pump() {
    let ready = spawn_hung_owner();
    ready.recv_timeout(Duration::from_secs(5)).expect("owner set up");

    // 2. A read on a worker thread blocks inside GetClipboardData (WM_RENDERFORMAT
    //    to a non-pumping owner). It must never run on the message pump.
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = copysync_core::clipboard::get_text();
        let _ = done_tx.send(r.is_ok());
    });

    // 1. Within a few seconds Windows flags the owner as not responding and the
    //    guard reports it, naming the owner process (this test binary).
    let start = Instant::now();
    let mut blocked = None;
    while start.elapsed() < Duration::from_secs(15) {
        if let Some(why) = copysync_core::clipboard::read_blocked() {
            blocked = Some(why);
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let why = blocked.expect("read_blocked() never reported the hung clipboard owner");
    assert!(why.contains("응답하지 않음"), "unexpected reason: {why}");
    let owner = copysync_core::clipboard::owner_name().unwrap_or_default().to_lowercase();
    assert!(owner.contains("win_hung_owner"), "owner name should be this test binary, got {owner:?}");

    // The worker read is still stuck (it would be forever); the pump thread —
    // this one — was never blocked.
    assert!(
        done_rx.recv_timeout(Duration::from_secs(2)).is_err(),
        "GetClipboardData returned despite a hung delayed-render owner — the reproduction no longer holds"
    );
    // Leave the stuck thread to die with the process (it cannot be unblocked:
    // that is the whole point of refusing to read in the first place).
}
