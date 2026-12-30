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
    IsWindow, MessageBoxW, SendMessageTimeoutW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_NULL,
};

use crate::state::State;
use crate::util;

/// How often the guard pings Beckon.
const PING_EVERY: Duration = Duration::from_secs(5);
/// How long Beckon may go without answering before it counts as hung.
const HANG_TIMEOUT_MS: u32 = 5000;
/// How long Beckon may take to exit after closing its main window.
const SHUTDOWN_GRACE_MS: u32 = 10_000;
/// How long to wait for an ended Beckon to be gone. Usually an instant, but a
/// thread stuck in a driver call holds the process up.
const GONE_MS: u32 = 30_000;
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
            if crate::shell::active() {
                "shell"
            } else {
                "taskbar"
            },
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

/// Ends Beckon and waits until it is gone. TerminateProcess returns before
/// that, and a new Beckon that starts while the old one is still there takes
/// it for a running one and quits: as the shell, that leaves an empty screen.
fn end(beckon: &Proc) {
    unsafe {
        let _ = TerminateProcess(beckon.0, 0xBEC0);
        if WaitForSingleObject(beckon.0, GONE_MS) != WAIT_OBJECT_0 {
            tracing::error!("Beckon is still there {GONE_MS} ms after ending it");
        }
    }
}

/// Beckon has exited: was it on purpose?
fn exit_outcome() -> Outcome {
    if State::load().clean_exit {
        Outcome::CleanExit
    } else {
        Outcome::Crashed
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
    // The guard only waits and pings: hand back the pages that loading the
    // whole exe touched (the working set settles at a megabyte or two).
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }

    let mut unanswered_since: Option<std::time::Instant> = None;
    let outcome = loop {
        let wait = unsafe { WaitForSingleObject(handle.0, PING_EVERY.as_millis() as u32) };
        if wait == WAIT_OBJECT_0 {
            break exit_outcome();
        }
        if wait != WAIT_TIMEOUT {
            tracing::error!("wait failed, treating Beckon as gone");
            break Outcome::Crashed;
        }
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            // The main window is gone: Beckon is shutting down. Give it time to finish.
            tracing::info!("Beckon's window closed; waiting for the process to exit");
            if unsafe { WaitForSingleObject(handle.0, SHUTDOWN_GRACE_MS) } == WAIT_OBJECT_0 {
                break exit_outcome();
            }
            tracing::error!(
                "Beckon did not exit {SHUTDOWN_GRACE_MS} ms after closing its window; ending it"
            );
            end(&handle);
            break exit_outcome();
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
        if answered.0 != 0 {
            unanswered_since = None;
            continue;
        }
        // No answer. SMTO_ABORTIFHUNG can return early, so measure the real silence
        // and only act after HANG_TIMEOUT_MS of it.
        let since = *unanswered_since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed().as_millis() < HANG_TIMEOUT_MS as u128 {
            continue;
        }
        if unsafe { WaitForSingleObject(handle.0, 0) } == WAIT_OBJECT_0 {
            break exit_outcome();
        }
        tracing::error!(
            ms = since.elapsed().as_millis() as u64,
            "Beckon stopped responding; ending it"
        );
        end(&handle);
        break Outcome::Hung;
    };

    match outcome {
        Outcome::CleanExit => tracing::info!("Beckon exited cleanly; guard done"),
        Outcome::Crashed | Outcome::Hung => recover(true),
    }
}

/// Puts the stock taskbar back, then restarts Beckon unless it keeps crashing.
fn recover(may_restart: bool) {
    // A new version that crashes or hangs before it has shown that it works:
    // the one before it is put back, and started below.
    let stepped_back = may_restart
        && crate::trial::active()
        && crate::install::running_installed()
        && crate::trial::go_back("it crashed or hung", false);
    if crate::shell::active() {
        recover_shell(may_restart, stepped_back);
        return;
    }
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

    let allow_restart = stepped_back
        || crate::config::Config::load().map_or(true, |c| c.general.restart_after_crash);
    if !allow_restart {
        return;
    }
    if count >= MAX_CRASHES {
        let log = crate::paths::log_dir();
        let text = util::wide(&format!(
            "Beckon crashed {count} times in 5 minutes, so the Windows taskbar is back and Beckon will stay off.\n\nTo report this, press Win+R, enter\n\"{}\" --report\nand send the file it makes.\n\nLogs: {}",
            std::env::current_exe().unwrap_or_default().display(),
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

/// Beckon was the shell and crashed: restart it as the shell, or after too many
/// crashes give the shell back to Explorer so the PC stays usable.
fn recover_shell(may_restart: bool, stepped_back: bool) {
    let mut st = State::load();
    let allow_restart = may_restart
        && (stepped_back
            || crate::config::Config::load().map_or(true, |c| c.general.restart_after_crash));
    let count = if may_restart {
        let n = st.record_crash(util::now_secs(), CRASH_WINDOW_SECS);
        st.save();
        n
    } else {
        0
    };
    if allow_restart && count < MAX_CRASHES {
        tracing::warn!(count, "Beckon (shell) crashed; restarting it as the shell");
        if crate::shell::spawn_self(&["--shell", "--session"]) {
            return;
        }
    }
    if crate::taskbar::primary().is_some() {
        return; // Explorer is already back
    }
    tracing::warn!(count, "bringing Explorer back as the shell");
    // The helper starts Explorer, waits for its taskbar, then starts Beckon as
    // a taskbar again (its own guard and the crash count still apply).
    if !crate::shell::spawn_self(&["--explorer-helper", "0", "1"]) {
        crate::shell::start_explorer();
    }
    if count >= MAX_CRASHES {
        let log = crate::paths::log_dir();
        let text = util::wide(&format!(
            "Beckon crashed {count} times in 5 minutes, so Explorer is your shell again.\n\nTo report this, press Win+R, enter\n\"{}\" --report\nand send the file it makes.\n\nLogs: {}",
            std::env::current_exe().unwrap_or_default().display(),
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
    }
}
