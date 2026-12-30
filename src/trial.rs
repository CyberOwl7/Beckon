//! A new version is on trial after Beckon updated itself: the version before
//! it stays next to it, and comes back if the new one doesn't start properly.
//!
//! Three things can notice that, each when the others can't: the guard sees a
//! crash or a hang, the new version itself counts starts that never got
//! anywhere, and the previous version, started with `--update-watch`, looks
//! from outside in case the new one doesn't come up at all.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, ReleaseMutex, TerminateProcess, WaitForSingleObject, INFINITE,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

use crate::state::State;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How long the new version has to run before it is kept.
pub const PASS_MS: u32 = 30_000;
/// It has to get there within this time.
const WATCH: Duration = Duration::from_secs(180);
/// Or be without its main window for no longer than this,
const GONE: Duration = Duration::from_secs(45);
/// and without any process at all for no longer than this.
const DEAD: Duration = Duration::from_secs(10);
/// Starts without passing after which it goes back.
const MAX_STARTS: u32 = 3;
const KEEP_BACKUPS: usize = 5;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Trial {
    pub from: String,
    pub to: String,
    /// Beckon is the shell, and is started as that again.
    pub shell: bool,
    pub starts: u32,
    /// Asked to quit before it passed: not a failure.
    pub quit: bool,
}

/// The version before the update, next to the installed one.
pub fn previous_exe() -> PathBuf {
    crate::install::install_dir().join("beckon.previous.exe")
}

/// Before the installed exe is replaced: keeps a copy of it and of the settings.
pub fn begin(shell: bool) -> Result<(), String> {
    let exe = crate::install::installed_exe();
    if !exe.exists() {
        return Ok(()); // nothing to go back to
    }
    let previous = previous_exe();
    std::fs::copy(&exe, &previous)
        .map_err(|e| format!("could not keep a copy of the current version: {e}"))?;
    back_up_settings();
    let trial = Trial {
        from: crate::install::installed_version().unwrap_or_default(),
        to: VERSION.into(),
        shell,
        ..Default::default()
    };
    tracing::info!(from = %trial.from, to = %trial.to, shell, "update on trial");
    State::change(|s| s.trial = Some(trial));
    Ok(())
}

/// The update could not be installed after all, or another version is.
pub fn cancel() {
    // Without one nothing is written: a first install has no state file yet,
    // and the first start is told by that.
    if State::load().trial.is_some() {
        State::change(|s| s.trial = None);
    }
}

/// Started as the previous version: see [`watch`].
pub const WATCH_ARG: &str = "--update-watch";

pub fn start_watch() {
    if State::load().trial.is_none() {
        return;
    }
    if let Err(e) = spawn(&previous_exe(), &[WATCH_ARG]) {
        tracing::warn!("nobody watches the new version start: {e}");
    }
}

fn spawn(exe: &Path, args: &[&str]) -> std::io::Result<()> {
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    std::process::Command::new(exe)
        .args(args)
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
}

/// How Beckon is started again after an update or a step back.
fn start_args(shell: bool) -> &'static [&'static str] {
    if shell {
        &["--shell", "--session"]
    } else {
        &[]
    }
}

#[derive(Debug, PartialEq)]
enum Start {
    Go,
    /// Counted: this is a start on trial.
    Counted,
    GoBack,
}

/// What a start of `version` means for the trial.
fn count_start(trial: &mut Option<Trial>, version: &str) -> Start {
    let Some(t) = trial else { return Start::Go };
    if t.to != version {
        // Another version was installed by hand since.
        *trial = None;
        return Start::Go;
    }
    if t.starts >= MAX_STARTS {
        return Start::GoBack;
    }
    t.starts += 1;
    t.quit = false;
    Start::Counted
}

/// The installed Beckon starts. True when it went back to the previous
/// version, which has been started instead of this one.
pub fn on_start(shell: bool) -> bool {
    if State::load().trial.is_none() {
        return false;
    }
    let mut start = Start::Go;
    State::change(|s| start = count_start(&mut s.trial, VERSION));
    if start != Start::GoBack {
        return false;
    }
    go_back("it never got ready", false)
        && spawn(&crate::install::installed_exe(), start_args(shell)).is_ok()
}

/// This run is on trial.
pub fn active() -> bool {
    State::load().trial.is_some_and(|t| t.to == VERSION)
}

/// It ran for a while without trouble: it stays.
pub fn passed() {
    if active() {
        tracing::info!(VERSION, "the update works; keeping it");
        State::change(|s| s.trial = None);
    }
}

/// Quit on purpose, before it passed.
pub fn on_quit() {
    if active() {
        State::change(|s| {
            if let Some(t) = s.trial.as_mut() {
                (t.quit, t.starts) = (true, 0);
            }
        });
    }
}

struct Lock(HANDLE);
impl Lock {
    fn take() -> Option<Lock> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Local\\Beckon.StepBack")).ok()?;
            WaitForSingleObject(h, INFINITE);
            Some(Lock(h))
        }
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// Puts the previous version back in place of the one on trial. False when
/// there is no trial (any more). `end` ends the new version first if it runs.
/// The caller starts the installed exe.
pub fn go_back(why: &str, end: bool) -> bool {
    let _one = Lock::take();
    let Some(trial) = State::load().trial else {
        return false;
    };
    tracing::error!(to = %trial.to, from = %trial.from, "the update failed ({why}); going back");
    if end {
        end_installed();
    }
    let exe = crate::install::installed_exe();
    let swapped = crate::install::swap_exe(&previous_exe(), &exe);
    if let Err(e) = &swapped {
        tracing::error!("could not go back to the previous version: {e}");
    } else {
        crate::install::set_installed_version(&trial.from);
    }
    let back = swapped.is_ok();
    State::change(|s| {
        s.trial = None;
        if back {
            s.skipped_update = Some(trial.to.clone());
            s.tell_step_back = true;
            s.staged_update = None;
            s.crashes.clear();
            s.shell_unready_starts = 0;
        }
    });
    back
}

/// The processes of the installed exe: Beckon and its guard.
fn installed_pids() -> Vec<u32> {
    let exe = crate::install::installed_exe();
    crate::quiet::processes()
        .into_iter()
        .filter(|(pid, name)| name == "beckon.exe" && *pid != std::process::id())
        .map(|(pid, _)| pid)
        .filter(|pid| {
            crate::util::exe_of_pid(*pid)
                .is_some_and(|p| p.eq_ignore_ascii_case(&exe.to_string_lossy()))
        })
        .collect()
}

fn end_installed() {
    for pid in installed_pids() {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
                let _ = TerminateProcess(h, 0xBEC0);
                WaitForSingleObject(h, 10_000);
                let _ = CloseHandle(h);
            }
        }
    }
}

/// `beckon.previous.exe --update-watch`: waits until the new version passed.
pub fn watch() {
    let begun = Instant::now();
    let (mut seen, mut alive) = (begun, begun);
    let why = loop {
        std::thread::sleep(Duration::from_secs(1));
        match State::load().trial {
            None => return,
            Some(t) if t.quit => return,
            Some(_) => {}
        }
        if crate::app::find_running().is_some() {
            seen = Instant::now();
        }
        if !installed_pids().is_empty() {
            alive = Instant::now();
        }
        if seen.elapsed() > GONE || alive.elapsed() > DEAD {
            break "it didn't come up";
        }
        if begun.elapsed() > WATCH {
            break "it didn't get ready";
        }
    };
    let shell = State::load().trial.is_some_and(|t| t.shell);
    if go_back(why, true) {
        if let Err(e) = spawn(&crate::install::installed_exe(), start_args(shell)) {
            tracing::error!("could not start the previous version: {e}");
        }
    }
}

/// Settings as they were before the update, in case the new version changes them.
fn back_up_settings() {
    let dir = crate::paths::data_dir().join("backups");
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join(format!("before-{VERSION}-{}.zip", crate::util::now_secs()));
    if let Err(e) = crate::backup::export(&file) {
        tracing::warn!("settings not backed up: {e}");
        return;
    }
    let Ok(all) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut ours: Vec<_> = all
        .flatten()
        .filter(|f| {
            let n = f.file_name().to_string_lossy().to_lowercase();
            n.starts_with("before-") && n.ends_with(".zip")
        })
        .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
        .collect();
    ours.sort_by_key(|(when, _)| std::cmp::Reverse(*when));
    for (_, old) in ours.into_iter().skip(KEEP_BACKUPS) {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trial() -> Option<Trial> {
        Some(Trial {
            from: "1.0.0".into(),
            to: "1.1.0".into(),
            ..Default::default()
        })
    }

    #[test]
    fn goes_back_after_starts_that_never_pass() {
        let mut t = trial();
        for _ in 0..MAX_STARTS {
            assert_eq!(count_start(&mut t, "1.1.0"), Start::Counted);
        }
        assert_eq!(count_start(&mut t, "1.1.0"), Start::GoBack);
    }

    #[test]
    fn another_version_ends_the_trial() {
        let mut t = trial();
        assert_eq!(count_start(&mut t, "1.2.0"), Start::Go);
        assert_eq!(t, None);
        assert_eq!(count_start(&mut t, "1.1.0"), Start::Go);
    }
}
