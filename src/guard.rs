//! The guard: a tiny second process that watches Beckon and brings the stock
//! taskbar back if Beckon crashes, hangs or is killed.

use std::os::windows::process::CommandExt;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, SendMessageTimeoutW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, WM_NULL,
};

use crate::state::State;
use crate::util;

/// How often the guard pings Beckon.
const PING_EVERY: Duration = Duration::from_secs(2);
/// How long Beckon may go without answering before it counts as hung.
const HANG_TIMEOUT_MS: u32 = 5000;
/// Crash limit for automatic restarts.
const MAX_CRASHES: usize = 3;
const CRASH_WINDOW_SECS: u64 = 5 * 60;

/// Starts a guard for the current process. Called by Beckon once its main window exists.
pub fn spawn(hwnd: isize) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("cannot find own exe to start guard: {e}");
            return;
        }
    };
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match std::process::Command::new(exe)
        .args([
            "--guard",
            &std::process::id().to_string(),
            &hwnd.to_string(),
        ])
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(child) => tracing::info!(pid = child.id(), "guard started"),
        Err(e) => tracing::error!("could not start guard: {e}"),
    }
}

struct Proc(HANDLE);
impl Drop for Proc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

enum Outcome {
    CleanExit,
    Crashed,
    Hung,
}

pub fn run(pid: u32, hwnd: isize) {
    let handle = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) } {
        Ok(h) => Proc(h),
        Err(e) => {
            // Beckon is already gone; make sure the taskbar is not left hidden.
            tracing::warn!("cannot open Beckon process {pid}: {e}");
            recover(false);
            return;
        }
    };
    let hwnd = util::isize_to_hwnd(hwnd);
    tracing::info!(pid, "guard watching Beckon");

    let outcome = loop {
        let wait = unsafe { WaitForSingleObject(handle.0, PING_EVERY.as_millis() as u32) };
        if wait == WAIT_OBJECT_0 {
            break if State::load().clean_exit {
                Outcome::CleanExit
            } else {
                Outcome::Crashed
            };
        }
        if wait != WAIT_TIMEOUT {
            tracing::error!("wait failed, treating Beckon as gone");
            break Outcome::Crashed;
        }
        let mut result = 0usize;
        let answered = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                HANG_TIMEOUT_MS,
                Some(&mut result),
            )
        };
        if answered.0 == 0 {
            // No answer: check the process did not simply exit during the ping.
            if unsafe { WaitForSingleObject(handle.0, 0) } == WAIT_OBJECT_0 {
                continue;
            }
            tracing::error!("Beckon stopped responding for {HANG_TIMEOUT_MS} ms; ending it");
            unsafe {
                let _ = TerminateProcess(handle.0, 0xBEC0);
            }
            break Outcome::Hung;
        }
    };

    match outcome {
        Outcome::CleanExit => tracing::info!("Beckon exited cleanly; guard done"),
        Outcome::Crashed | Outcome::Hung => recover(true),
    }
}

/// Puts the stock taskbar back, then restarts Beckon unless it keeps crashing.
fn recover(may_restart: bool) {
    let mut st = State::load();
    let was_hidden = st.taskbar_hidden;
    crate::taskbar::restore(&mut st);
    if was_hidden {
        crate::taskbar::broadcast_taskbar_created();
    }
    if !may_restart {
        return;
    }
    let count = st.record_crash(util::now_secs(), CRASH_WINDOW_SECS);
    st.save();
    tracing::warn!(count, "Beckon crashed; stock taskbar restored");

    let allow_restart = crate::config::Config::load()
        .map(|c| c.general.restart_after_crash)
        .unwrap_or(true);
    if !allow_restart {
        return;
    }
    if count >= MAX_CRASHES {
        let log = crate::paths::log_dir();
        let text = util::wide(&format!(
            "Beckon crashed {count} times in 5 minutes, so the Windows taskbar is back and Beckon will stay off.\n\nLogs: {}",
            log.display()
        ));
        unsafe {
            MessageBoxW(
                None,
                util::pcwstr(&text),
                w!("Beckon"),
                MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
            );
        }
        return;
    }
    match std::env::current_exe().map(|exe| std::process::Command::new(exe).spawn()) {
        Ok(Ok(_)) => tracing::info!("Beckon restarted"),
        Ok(Err(e)) | Err(e) => tracing::error!("could not restart Beckon: {e}"),
    }
}
