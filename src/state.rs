//! Crash-safety state, persisted so that any Beckon process (or the guard)
//! can put the Windows taskbar back exactly as it was.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::Duration;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// True while Beckon has the Windows taskbar hidden.
    pub taskbar_hidden: bool,
    /// The user's own taskbar auto-hide setting before Beckon changed it.
    pub original_autohide: Option<bool>,
    /// Set when Beckon exits on purpose. The guard restarts Beckon only when this is false.
    pub clean_exit: bool,
    /// `clean_exit` as the running Beckon found it. None before a second start.
    pub previous_exit_clean: Option<bool>,
    /// Unix times of recent crashes, used for the restart limit.
    pub crashes: Vec<u64>,
    /// The user said no to installing this portable copy; don't ask again.
    pub install_declined: bool,
    /// Unix time of the last check for a newer release.
    pub last_update_check: u64,
    /// The folder the notification package was last registered for.
    pub package_dir: Option<String>,
    /// Hash of the package manifest last registered (a new one re-registers).
    pub package_manifest: Option<String>,
    /// Sign-ins in a row where Beckon, started as the shell, never got ready.
    pub shell_unready_starts: u32,
    /// The question about automatic updates was on the screen: never again.
    pub asked_updates: bool,
    /// The newer version that is downloaded and waits to be installed.
    pub staged_update: Option<String>,
    /// A version that didn't start properly here; not installed by itself again.
    pub skipped_update: Option<String>,
    /// Beckon went back from `skipped_update` and hasn't said so yet.
    pub tell_step_back: bool,
    /// Beckon is new here (it found no settings), and the user hasn't been on
    /// its bar yet.
    pub new_here: bool,
    /// The step of the welcome that someone new is at.
    pub welcome: Option<u32>,
    /// The version installed last, until it has shown that it works.
    pub trial: Option<crate::trial::Trial>,
}

/// Held while the file is read, changed and written back, so that two threads
/// or two of Beckon's processes (the guard, an updater) don't undo each
/// other's change. Released in this order.
struct OneAtATime {
    _process: Option<Turn>,
    _thread: Option<MutexGuard<'static, ()>>,
}

/// Gives up waiting after a second: a crash can stop a thread that holds it,
/// and the taskbar must still come back.
fn one_at_a_time() -> OneAtATime {
    static LOCK: Mutex<()> = Mutex::new(());
    let thread = (0..100).find_map(|_| match LOCK.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => {
            std::thread::sleep(Duration::from_millis(10));
            None
        }
    });
    OneAtATime {
        _process: Turn::take(),
        _thread: thread,
    }
}

/// A turn among the processes, by a named mutex.
struct Turn(HANDLE);

impl Turn {
    fn take() -> Option<Turn> {
        unsafe {
            let h = CreateMutexW(None, false, w!("Local\\Beckon.State")).ok()?;
            // Abandoned: the process that had it crashed, so it is ours too.
            match WaitForSingleObject(h, 1000) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Some(Turn(h)),
                _ => {
                    let _ = CloseHandle(h);
                    None
                }
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

impl State {
    pub fn load() -> State {
        Self::load_from(&crate::paths::state_file())
    }

    fn load_from(path: &Path) -> State {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("state file unreadable, starting fresh: {e}");
                State::default()
            }),
            Err(_) => State::default(),
        }
    }

    /// Beckon starts: until it exits on purpose, this run counts as a crash.
    /// `first` when there was no run before it.
    pub fn started(&mut self, first: bool) {
        self.previous_exit_clean = (!first).then_some(self.clean_exit);
        self.clean_exit = false;
    }

    /// Whether the last exit was on purpose. While Beckon runs, `clean_exit`
    /// is about this run and always false.
    pub fn last_exit_clean(&self, running: bool) -> Option<bool> {
        match running {
            true => self.previous_exit_clean,
            false => Some(self.clean_exit),
        }
    }

    /// Only for `change` and `save_mine`, which hold the lock.
    fn save(&self) {
        let path = crate::paths::state_file();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = match toml::to_string(self) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("could not serialize state: {e}");
                return;
            }
        };
        if let Err(e) = crate::util::write_durable(&path, text) {
            tracing::error!("could not save state: {e}");
        }
    }

    /// Saves what the running Beckon decides (the taskbar and exit fields) on
    /// top of the file as it is now, and takes over the rest from it. Beckon
    /// keeps its copy for the whole run while the guard, the updater and the
    /// installer write other fields: saving the whole copy would undo those.
    pub fn save_mine(&mut self) {
        let _one = one_at_a_time();
        let mut disk = State::load();
        disk.taskbar_hidden = self.taskbar_hidden;
        disk.original_autohide = self.original_autohide;
        disk.clean_exit = self.clean_exit;
        *self = disk;
        self.save();
    }

    /// Remembers a user without settings as new. Call it before the config is
    /// read for the first time: that writes one.
    pub fn note_new_user() {
        if !crate::paths::config_file().exists() {
            let first = !crate::paths::state_file().exists();
            State::change(|s| {
                s.new_here = true;
                s.welcome = Some(0);
                // No run before this one that could have ended badly.
                s.clean_exit |= first;
            });
        }
    }

    /// Changes the file as it is now, from any thread.
    pub fn change(f: impl FnOnce(&mut State)) {
        let _one = one_at_a_time();
        let mut disk = State::load();
        f(&mut disk);
        disk.save();
    }

    /// Records a crash now and returns how many crashes fall inside `window_secs`.
    pub fn record_crash(&mut self, now: u64, window_secs: u64) -> usize {
        self.crashes
            .retain(|t| now.saturating_sub(*t) <= window_secs);
        self.crashes.push(now);
        self.crashes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_exit_is_the_one_before_this_run() {
        let mut s = State::default();
        s.started(true);
        assert_eq!(s.last_exit_clean(true), None);
        // It exits on purpose, then runs again.
        s.clean_exit = true;
        assert_eq!(s.last_exit_clean(false), Some(true));
        s.started(false);
        assert_eq!(s.last_exit_clean(true), Some(true));
        // That run crashes; the guard starts the next one.
        assert_eq!(s.last_exit_clean(false), Some(false));
        s.started(false);
        assert_eq!(s.last_exit_clean(true), Some(false));
        // It is still known after the file was read again.
        let read: State = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(read.last_exit_clean(true), Some(false));
    }
}
