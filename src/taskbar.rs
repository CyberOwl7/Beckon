//! Hiding and restoring the Windows taskbar. Explorer keeps running the whole
//! time; Beckon only hides its taskbar windows and turns on auto-hide so the
//! reserved screen space is released.

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Shell::{
    ABM_GETSTATE, ABM_SETSTATE, ABS_ALWAYSONTOP, ABS_AUTOHIDE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::state::State;

/// Every Explorer taskbar window: the primary one and one per extra monitor.
pub fn taskbar_windows() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        if let Some(h) = primary() {
            out.push(h);
        }
        let mut after: Option<HWND> = None;
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            out.push(h);
            after = Some(h);
        }
    }
    out
}

/// True if `hwnd` is one of Explorer's taskbar windows.
pub fn is_taskbar_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    let name = String::from_utf16_lossy(&buf[..n]);
    name == "Shell_TrayWnd" || name == "Shell_SecondaryTrayWnd"
}

/// Explorer's primary taskbar window, seen from any process: skips the
/// tray host window of a running Beckon (same class name), whichever
/// Beckon process asks. Used by the updater, a separate process.
pub fn explorer_primary() -> Option<HWND> {
    let beckon = crate::app::find_running().map(|h| {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        pid
    });
    let me = std::process::id();
    let mut after: Option<HWND> = None;
    unsafe {
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_TrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid != me && Some(pid) != beckon {
                return Some(h);
            }
            after = Some(h);
        }
    }
    None
}

/// Explorer's primary taskbar window. Beckon's own tray host uses the same
/// class name, so windows of this process are skipped.
pub fn primary() -> Option<HWND> {
    let me = std::process::id();
    let mut after: Option<HWND> = None;
    unsafe {
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_TrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid != me {
                return Some(h);
            }
            after = Some(h);
        }
    }
    None
}

fn appbar_data() -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: primary().unwrap_or_default(),
        ..Default::default()
    }
}

pub fn get_autohide() -> bool {
    let mut abd = appbar_data();
    let s = crate::tray::appbar(ABM_GETSTATE, &mut abd) as u32;
    s & ABS_AUTOHIDE != 0
}

pub fn set_autohide(on: bool) {
    let mut abd = appbar_data();
    abd.lParam = LPARAM(if on {
        ABS_AUTOHIDE as isize
    } else {
        ABS_ALWAYSONTOP as isize
    });
    crate::tray::appbar(ABM_SETSTATE, &mut abd);
}

fn show_all(show: bool) {
    for h in taskbar_windows() {
        unsafe {
            let _ = ShowWindow(h, if show { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// Hides the taskbar, remembering the user's own auto-hide setting first.
pub fn hide(state: &mut State) {
    if crate::shell::active() {
        return; // no Explorer taskbar to hide
    }
    if !state.taskbar_hidden || state.original_autohide.is_none() {
        state.original_autohide = Some(get_autohide());
    }
    // Write the state before touching anything, so a crash in between is recoverable.
    state.taskbar_hidden = true;
    state.save();
    set_autohide(true);
    show_all(false);
    tracing::info!("taskbar hidden");
}

/// Re-hides taskbar windows that Explorer showed again (no state change).
pub fn rehide() {
    show_all(false);
}

/// Shows the taskbar and puts auto-hide back the way the user had it. Safe to call any time.
pub fn restore(state: &mut State) {
    if crate::shell::active() {
        return;
    }
    if let Some(orig) = state.original_autohide.take() {
        set_autohide(orig);
    } else if state.taskbar_hidden {
        set_autohide(false);
    }
    show_all(true);
    state.taskbar_hidden = false;
    state.save();
    tracing::info!("taskbar restored");
}

/// Restore using only the state file, for crash paths where no live state exists.
pub fn restore_from_disk() {
    let mut st = State::load();
    restore(&mut st);
}

/// Asks every app to re-add its tray icon to the Windows tray. Windows sends this
/// message itself whenever Explorer recreates the taskbar. Posted, not sent, so a
/// slow or hung app cannot delay the caller.
pub fn broadcast_taskbar_created() {
    unsafe {
        let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        if msg != 0 {
            let _ = PostMessageW(Some(HWND_BROADCAST), msg, WPARAM(0), LPARAM(0));
        }
    }
}
