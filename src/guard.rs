//! The guard: a tiny second process that watches Beckon and brings the stock
//! taskbar back if Beckon crashes, hangs or is killed.

use std::os::windows::process::CommandExt;
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, DETACHED_PROCESS,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetPropW, GetSystemMetrics, IsWindow, SendMessageTimeoutW, SetPropW, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, SM_SHUTTINGDOWN, WM_NULL,
};

use crate::state::State;
use crate::util;

/// How often the guard pings Beckon.
const PING_EVERY: Duration = Duration::from_secs(5);
/// How long Beckon may go without answering before it counts as hung.
const HANG_TIMEOUT_MS: u32 = 5000;
/// The same while it is still starting, which answers nothing and can be slow
/// during sign-in.
const START_TIMEOUT_MS: u32 = 60_000;
/// How long after a guard went away the next one starts.
const AGAIN_AFTER: Duration = Duration::from_secs(2);
/// A guard that ran this long didn't fail because of Beckon.
const LASTED: Duration = Duration::from_secs(10 * 60);
/// Guards that may go away one after the other.
const MAX_LOST: u32 = 5;
/// How long Beckon may take to exit after closing its main window.
const SHUTDOWN_GRACE_MS: u32 = 10_000;
/// How long to wait for an ended Beckon to be gone. Usually an instant, but a
/// thread stuck in a driver call holds the process up.
const GONE_MS: u32 = 30_000;
/// Crash limit for automatic restarts.
const MAX_CRASHES: usize = 3;
const CRASH_WINDOW_SECS: u64 = 5 * 60;

/// Set on the main window once Beckon answers messages.
const READY: PCWSTR = w!("Beckon.Ready");

/// Starts a guard for the current process, and a new one whenever it goes
/// away. Called by Beckon as soon as its main window exists.
pub fn start(hwnd: isize) {
    let watched = std::thread::Builder::new()
        .name("beckon-guard-watch".into())
        .spawn(move || keep_guarded(hwnd));
    if let Err(e) = watched {
        tracing::error!("nobody watches the guard: {e}");
        spawn(hwnd);
    }
}

/// Tells the guard that Beckon is up: from now on it has to answer promptly.
pub fn ready(hwnd: HWND) {
    if let Err(e) = unsafe { SetPropW(hwnd, READY, Some(HANDLE(std::ptr::dangling_mut()))) } {
        tracing::warn!("could not tell the guard that Beckon is ready: {e}");
    }
}

/// The guard only ends by itself after Beckon did. When it is gone earlier,
/// somebody ended it or it crashed, and nothing would bring the taskbar or the
/// shell back any more.
fn keep_guarded(hwnd: isize) {
    let mut lost = 0;
    while let Some(mut guard) = spawn(hwnd) {
        let began = std::time::Instant::now();
        let _ = guard.wait();
        // Signing out ends both, and so does whoever ends every Beckon.
        std::thread::sleep(AGAIN_AFTER);
        let window = util::isize_to_hwnd(hwnd);
        if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 || !IsWindow(Some(window)).as_bool() } {
            return;
        }
        lost = lost_in_a_row(lost, began.elapsed());
        if lost > MAX_LOST {
            tracing::error!("the guard keeps going away; going on without one");
            return;
        }
        tracing::warn!("the guard is gone; starting a new one");
    }
}

/// How many guards in a row didn't last, with one more that ran for `ran`.
fn lost_in_a_row(before: u32, ran: Duration) -> u32 {
    if ran > LASTED {
        1
    } else {
        before + 1
    }
}

fn spawn(hwnd: isize) -> Option<std::process::Child> {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("cannot find own exe to start guard: {e}");
            return None;
        }
    };
    let shell = crate::shell::active();
    let mut guard = std::process::Command::new(exe);
    guard.args([
        "--guard",
        &std::process::id().to_string(),
        &hwnd.to_string(),
        if shell { "shell" } else { "taskbar" },
    ]);
    if crate::shell::run_startup() {
        guard.arg(crate::shell::STARTUP_ARG);
    }
    match guard
        .creation_flags(DETACHED_PROCESS.0 | CREATE_NO_WINDOW.0)
        .spawn()
    {
        Ok(child) => {
            tracing::info!(pid = child.id(), "guard started");
            Some(child)
        }
        Err(e) => {
            tracing::error!("could not start guard: {e}");
            None
        }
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

/// How long Beckon may be silent before it counts as hung.
fn patience_ms(ready: bool) -> u32 {
    if ready {
        HANG_TIMEOUT_MS
    } else {
        START_TIMEOUT_MS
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
    let mut ready = false;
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
        if !ready && !unsafe { GetPropW(hwnd, READY) }.is_invalid() {
            // It was busy starting until now: count from here.
            ready = true;
            unanswered_since = None;
        }
        // No answer. SMTO_ABORTIFHUNG can return early, so measure the real silence
        // and only act after enough of it.
        let since = *unanswered_since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed().as_millis() < patience_ms(ready) as u128 {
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
    let count = count_crash();
    tracing::warn!(count, "Beckon crashed; stock taskbar restored");

    let allow_restart = stepped_back
        || crate::config::Config::load_usable()
            .general
            .restart_after_crash;
    if !allow_restart {
        return;
    }
    if count >= MAX_CRASHES {
        give_up(
            count,
            "the Windows taskbar is back and Beckon will stay off",
        );
        return;
    }
    match std::env::current_exe().map(|exe| std::process::Command::new(exe).spawn()) {
        Ok(Ok(_)) => tracing::info!("Beckon restarted"),
        Ok(Err(e)) | Err(e) => tracing::error!("could not restart Beckon: {e}"),
    }
}

/// Notes a crash; how many there were lately.
fn count_crash() -> usize {
    let mut count = 0;
    State::change(|s| count = s.record_crash(util::now_secs(), CRASH_WINDOW_SECS));
    count
}

/// Beckon was the shell and crashed: restart it as the shell, or after too many
/// crashes give the shell back to Explorer so the PC stays usable.
fn recover_shell(may_restart: bool, stepped_back: bool) {
    let allow_restart = may_restart
        && (stepped_back
            || crate::config::Config::load_usable()
                .general
                .restart_after_crash);
    let count = if may_restart { count_crash() } else { 0 };
    if allow_restart && count < MAX_CRASHES {
        tracing::warn!(count, "Beckon (shell) crashed; restarting it as the shell");
        let mut args = vec!["--shell", "--session"];
        if crate::shell::run_startup() {
            args.push(crate::shell::STARTUP_ARG);
        }
        if crate::shell::spawn_self(&args) {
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
        give_up(count, "Explorer is your shell again");
    }
}

/// Says that Beckon crashed too often to start it again, and what is so `now`.
fn give_up(count: usize, now: &str) {
    crate::install::show_message(&format!(
        "Beckon crashed {count} times in 5 minutes, so {now}.\n\nTo report this, press Win+R, enter\n\"{}\" --report\nand send the file it makes.\n\nLogs: {}",
        std::env::current_exe().unwrap_or_default().display(),
        crate::paths::log_dir().display()
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_that_lasted_does_not_count_against_the_next() {
        let short = Duration::from_secs(3);
        let lost = (0..MAX_LOST).fold(0, |n, _| lost_in_a_row(n, short));
        assert_eq!(lost, MAX_LOST);
        assert_eq!(lost_in_a_row(lost, LASTED * 2), 1);
    }

    #[test]
    fn starting_may_take_longer_than_answering() {
        assert!(patience_ms(false) > patience_ms(true));
    }
}
