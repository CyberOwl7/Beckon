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
/// It has to get there within this time after its first start.
const WATCH: Duration = Duration::from_secs(180);
/// Or be without its main window for no longer than this,
const GONE: Duration = Duration::from_secs(45);
/// and without any process at all for no longer than this.
const DEAD: Duration = Duration::from_secs(10);
/// The same before its first start, when Windows registers the package first.
const REGISTERING: Duration = Duration::from_secs(120);
/// How long to wait for the version before to quit, if it didn't in time.
const OLD_STAYS: Duration = Duration::from_secs(300);
/// Once it quit, how long whoever starts Beckon next gets to do it.
const OLD_GONE: Duration = Duration::from_secs(5);
/// How often the watch looks.
const LOOK: Duration = Duration::from_secs(1);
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
    // An earlier update that is installed but never started: the version to go
    // back to is still the one before that.
    let kept = State::load()
        .trial
        .filter(|t| t.starts == 0 && !t.quit && previous.exists());
    let from = match kept {
        Some(t) => t.from,
        None => {
            crate::install::copy_flushed(&exe, &previous)
                .map_err(|e| format!("could not keep a copy of the current version: {e}"))?;
            crate::install::installed_version().unwrap_or_default()
        }
    };
    back_up_settings();
    let trial = Trial {
        from,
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
/// After it: the package is being registered, so the first start takes longer.
pub const REGISTERING_ARG: &str = "--registering";

pub fn start_watch(registering: bool) {
    if State::load().trial.is_none() {
        return;
    }
    let args: &[&str] = if registering {
        &[WATCH_ARG, REGISTERING_ARG]
    } else {
        &[WATCH_ARG]
    };
    if let Err(e) = spawn(&previous_exe(), args) {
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
    crate::util::processes()
        .into_iter()
        .filter(|p| p.exe == "beckon.exe" && p.pid != std::process::id())
        .map(|p| p.pid)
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

#[derive(Debug, PartialEq)]
enum Look {
    Wait,
    /// The version before is gone and nobody started the new one yet.
    Start,
    GoBack(&'static str),
    /// The version before keeps running: the trial begins at the next start.
    Leave,
}

/// What the watch has seen so far. It adds up the time between its looks
/// instead of reading a clock, which goes on while the PC sleeps.
struct Watch {
    /// How long the new version may take to start for the first time.
    first: Duration,
    /// Since the first start.
    ran: Duration,
    /// Without a main window, and without a process.
    gone: Duration,
    dead: Duration,
    /// How long the version before still ran.
    old: Duration,
    started: bool,
}

impl Watch {
    fn new(registering: bool) -> Watch {
        Watch {
            first: if registering { REGISTERING } else { DEAD },
            ran: Duration::ZERO,
            gone: Duration::ZERO,
            dead: Duration::ZERO,
            old: Duration::ZERO,
            started: false,
        }
    }

    /// `starts` of the new version so far, and whether a Beckon has its main
    /// window up and the installed exe runs. `passed` since the last look.
    fn look(&mut self, passed: Duration, starts: u32, window: bool, process: bool) -> Look {
        // Much more than a look apart: the PC slept.
        let passed = passed.min(LOOK * 3);
        if starts == 0 && window {
            // A start is counted before the window is there: this is the old one.
            self.old += passed;
            (self.gone, self.dead) = (Duration::ZERO, Duration::ZERO);
            return if self.old > OLD_STAYS {
                Look::Leave
            } else {
                Look::Wait
            };
        }
        if starts > 0 && !self.started {
            self.started = true;
            (self.gone, self.dead) = (Duration::ZERO, Duration::ZERO);
        }
        self.gone = if window {
            Duration::ZERO
        } else {
            self.gone + passed
        };
        self.dead = if process {
            Duration::ZERO
        } else {
            self.dead + passed
        };
        if !self.started {
            if !self.old.is_zero() && self.gone > OLD_GONE {
                self.old = Duration::ZERO;
                (self.gone, self.dead) = (Duration::ZERO, Duration::ZERO);
                return Look::Start;
            }
            if self.dead > self.first || self.gone > self.first.max(GONE) {
                return Look::GoBack("it didn't come up");
            }
            return Look::Wait;
        }
        self.ran += passed;
        if self.gone > GONE || self.dead > DEAD {
            Look::GoBack("it didn't come up")
        } else if self.ran > WATCH {
            Look::GoBack("it didn't get ready")
        } else {
            Look::Wait
        }
    }
}

/// `beckon.previous.exe --update-watch`: waits until the new version passed.
pub fn watch(registering: bool) {
    let mut watch = Watch::new(registering);
    let mut last = Instant::now();
    let (why, shell) = loop {
        std::thread::sleep(LOOK);
        let trial = match State::load().trial {
            None => return,
            Some(t) if t.quit => return,
            Some(t) => t,
        };
        let passed = last.elapsed();
        last = Instant::now();
        let window = crate::app::find_running().is_some();
        let process = !installed_pids().is_empty();
        match watch.look(passed, trial.starts, window, process) {
            Look::Wait => {}
            Look::Leave => {
                tracing::info!("the version before keeps running; the update starts next time");
                return;
            }
            Look::Start => {
                tracing::info!("the version before quit; starting the new one");
                if let Err(e) = spawn(&crate::install::installed_exe(), start_args(trial.shell)) {
                    tracing::error!("could not start the new version: {e}");
                }
            }
            Look::GoBack(why) => break (why, trial.shell),
        }
    };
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

    /// Looks `n` times, a second apart; the last answer, or the first that isn't Wait.
    fn looks(w: &mut Watch, n: u32, starts: u32, window: bool, process: bool) -> Look {
        for _ in 0..n {
            match w.look(LOOK, starts, window, process) {
                Look::Wait => {}
                other => return other,
            }
        }
        Look::Wait
    }

    #[test]
    fn sleep_does_not_count_as_a_failed_start() {
        let mut w = Watch::new(false);
        assert_eq!(looks(&mut w, 20, 1, true, true), Look::Wait);
        let night = Duration::from_secs(8 * 3600);
        assert_eq!(w.look(night, 1, true, true), Look::Wait);
        assert_eq!(w.look(night, 1, false, false), Look::Wait);
        assert_eq!(looks(&mut w, 20, 1, true, true), Look::Wait);
    }

    #[test]
    fn goes_back_when_the_new_version_does_not_work() {
        let back =
            |starts, window, process| looks(&mut Watch::new(false), 400, starts, window, process);
        assert_eq!(back(0, false, false), Look::GoBack("it didn't come up"));
        assert_eq!(back(1, false, false), Look::GoBack("it didn't come up"));
        assert_eq!(back(1, false, true), Look::GoBack("it didn't come up"));
        assert_eq!(back(1, true, true), Look::GoBack("it didn't get ready"));
    }

    #[test]
    fn waits_for_the_package() {
        let mut w = Watch::new(true);
        assert_eq!(looks(&mut w, 100, 0, false, false), Look::Wait);
        // From its first start on, it has the usual time.
        assert_eq!(looks(&mut w, 40, 1, false, true), Look::Wait);
        assert_eq!(looks(&mut w, 30, 1, true, true), Look::Wait);
        assert_ne!(
            looks(&mut Watch::new(true), 130, 0, false, false),
            Look::Wait
        );
    }

    #[test]
    fn an_old_version_that_stays_is_not_a_failure() {
        assert_eq!(
            looks(&mut Watch::new(false), 400, 0, true, false),
            Look::Leave
        );
        // It quits late, and nobody starts the new one.
        let mut w = Watch::new(false);
        assert_eq!(looks(&mut w, 60, 0, true, false), Look::Wait);
        assert_eq!(looks(&mut w, 8, 0, false, false), Look::Start);
        assert_eq!(looks(&mut w, 8, 0, false, false), Look::Wait);
        assert_eq!(looks(&mut w, 30, 1, true, true), Look::Wait);
    }
}
