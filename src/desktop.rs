//! The optional desktop (wallpaper and icons) while Beckon is the shell.
//!
//! Beckon itself draws nothing: with a `[desktop]` switch on it starts a second
//! process, `beckon --desktop <pid>`, that owns one window behind all others.
//! With both switches off that process does not exist. It is separate because
//! wallpaper pictures and Windows' folder code (with every program's menu
//! add-ons) are heavy and can crash; the bar must not pay for either.
//!
//! This file is Beckon's side: starting it, telling it about changed settings,
//! and starting it again after a crash. `window` is the other side.

mod contents;
mod dropping;
mod icons;
pub mod wallpaper;
pub mod window;

use std::cell::RefCell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessId, RegisterWaitForSingleObject, UnregisterWait, INFINITE,
    WT_EXECUTEONLYONCE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, PostMessageW, WM_APP,
};

use crate::config::DesktopCfg;
use crate::util;

/// Class of the desktop window.
pub const CLASS: PCWSTR = w!("Beckon.Desktop");
/// To Beckon's main window: the desktop process with the pid in wparam ended.
pub const WM_BECKON_DESKTOP_GONE: u32 = WM_APP + 77;
/// To the desktop window: read config.toml again (and exit if both switches are off).
const WM_DESKTOP_RELOAD: u32 = WM_APP + 1;

/// Crashes within `CRASH_WINDOW_SECS` after which the desktop stays black.
const MAX_CRASHES: usize = 3;
const CRASH_WINDOW_SECS: u64 = 5 * 60;

struct Helper {
    pid: u32,
    process: HANDLE,
    wait: HANDLE,
}

impl Drop for Helper {
    fn drop(&mut self) {
        unsafe {
            if !self.wait.is_invalid() {
                let _ = UnregisterWait(self.wait);
            }
            let _ = CloseHandle(self.process);
        }
    }
}

#[derive(Default)]
struct Host {
    cfg: DesktopCfg,
    helper: Option<Helper>,
    /// When it crashed lately (unix seconds).
    crashes: Vec<u64>,
}

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

/// Applies the settings. Call on the main thread whenever they were (re)read.
pub fn apply(cfg: &DesktopCfg, main: HWND) {
    if !crate::shell::active() {
        return; // Explorer draws the desktop
    }
    HOST.with(|h| {
        let mut h = h.borrow_mut();
        let changed = h.cfg != *cfg;
        h.cfg = cfg.clone();
        if !cfg.any() {
            h.crashes.clear();
        }
        match &h.helper {
            // It reads the settings itself, and exits when both are off. Too
            // early for a window means it has yet to read them at all.
            Some(helper) if changed => {
                if let Some(w) = window_of(helper.pid) {
                    unsafe {
                        let _ = PostMessageW(Some(w), WM_DESKTOP_RELOAD, WPARAM(0), LPARAM(0));
                    }
                }
            }
            Some(_) => {}
            None if cfg.any() && changed => h.helper = start(main),
            None => {}
        }
    });
}

/// The desktop process ended (`WM_BECKON_DESKTOP_GONE`): starts it again if it
/// is still wanted and not crashing over and over.
pub fn gone(pid: u32, main: HWND) {
    HOST.with(|h| {
        let mut h = h.borrow_mut();
        let Some(helper) = h.helper.take_if(|x| x.pid == pid) else {
            return;
        };
        let mut code = 0u32;
        unsafe {
            let _ = GetExitCodeProcess(helper.process, &mut code);
        }
        drop(helper);
        if !h.cfg.any() || crate::shell::leaving() {
            return;
        }
        // A clean exit counts too: it can mean off and on again in one moment,
        // but must never turn into starting it over and over.
        let again = may_restart(&mut h.crashes, util::now_secs());
        tracing::warn!(code, again, "the desktop process ended while it is on");
        if again {
            h.helper = start(main);
        }
    });
}

/// Notes a crash at `now`; false once there were too many lately.
fn may_restart(crashes: &mut Vec<u64>, now: u64) -> bool {
    crashes.retain(|t| now.saturating_sub(*t) < CRASH_WINDOW_SECS);
    crashes.push(now);
    crashes.len() < MAX_CRASHES
}

fn window_of(pid: u32) -> Option<HWND> {
    let mut last = None;
    loop {
        let w = unsafe { FindWindowExW(None, last, CLASS, PCWSTR::null()) }.ok()?;
        let mut owner = 0u32;
        unsafe {
            GetWindowThreadProcessId(w, Some(&mut owner));
        }
        if owner == pid {
            return Some(w);
        }
        last = Some(w);
    }
}

/// Thread pool: tells the main window (the context) that the process ended.
unsafe extern "system" fn ended(ctx: *mut core::ffi::c_void, _timed_out: u8) {
    let ctx = Box::from_raw(ctx as *mut (isize, u32));
    let _ = PostMessageW(
        Some(util::isize_to_hwnd(ctx.0)),
        WM_BECKON_DESKTOP_GONE,
        WPARAM(ctx.1 as usize),
        LPARAM(0),
    );
}

fn start(main: HWND) -> Option<Helper> {
    let exe = std::env::current_exe().ok()?;
    let line = format!("\"{}\" --desktop {}", exe.display(), std::process::id());
    // What is opened from the icons must not inherit Beckon's package.
    let process = match crate::apps::spawn_outside_package(&line, None) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("could not start the desktop process: {e}");
            return None;
        }
    };
    let mut helper = Helper {
        pid: unsafe { GetProcessId(process) },
        process,
        wait: HANDLE::default(),
    };
    let ctx = Box::into_raw(Box::new((util::hwnd_to_isize(main), helper.pid)));
    let waiting = unsafe {
        RegisterWaitForSingleObject(
            &mut helper.wait,
            process,
            Some(ended),
            Some(ctx as *const _),
            INFINITE,
            WT_EXECUTEONLYONCE,
        )
    };
    if let Err(e) = waiting {
        // Only a restart after a crash is lost.
        tracing::warn!("cannot watch the desktop process: {e}");
        drop(unsafe { Box::from_raw(ctx) });
    }
    tracing::info!(pid = helper.pid, "desktop process started");
    Some(helper)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_up_after_three_crashes_in_five_minutes() {
        let mut c = Vec::new();
        assert!(may_restart(&mut c, 1000));
        assert!(may_restart(&mut c, 1010));
        assert!(!may_restart(&mut c, 1020));
        // Old crashes don't count.
        let mut c = Vec::new();
        assert!(may_restart(&mut c, 1000));
        assert!(may_restart(&mut c, 1400));
        assert!(may_restart(&mut c, 1500));
    }
}
