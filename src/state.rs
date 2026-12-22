//! Crash-safety state, persisted so that any Beckon process (or the guard)
//! can put the Windows taskbar back exactly as it was.

use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::Duration;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// True while Beckon has the Windows taskbar hidden.
    pub taskbar_hidden: bool,
    /// The user's own taskbar auto-hide setting before Beckon changed it.
    pub original_autohide: Option<bool>,
    /// Set when Beckon exits on purpose. The guard restarts Beckon only when this is false.
    pub clean_exit: bool,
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
}

/// Held while the file is read, changed and written back, so that two threads
/// don't undo each other's change. Gives up waiting after a second: a crash
/// can stop a thread that holds it, and the taskbar must still come back.
fn one_at_a_time() -> Option<MutexGuard<'static, ()>> {
    static LOCK: Mutex<()> = Mutex::new(());
    for _ in 0..100 {
        match LOCK.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    None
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

    /// Writes atomically (temp file + rename) so a crash mid-write never leaves a torn file.
    pub fn save(&self) {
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
        if let Err(e) = crate::util::write_atomic(&path, text) {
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
