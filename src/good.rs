//! The last settings files that worked.
//!
//! A settings file with a typo, or damaged by a power cut, can't be read, and
//! plain defaults in its place would forget things that matter, such as the
//! startup apps that are turned off. So the running Beckon keeps a copy of
//! each file it could read in `%LOCALAPPDATA%\Beckon\last-good`, uses that
//! copy when the file doesn't work, and says so on a card.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;

/// Only the running Beckon keeps copies, not its guard or an installer.
static KEEP: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TOLD: Cell<bool> = const { Cell::new(false) };
}

pub fn keep_from_now_on() {
    KEEP.store(true, Ordering::Relaxed);
}

fn copy_of(file: &Path) -> PathBuf {
    crate::paths::data_dir()
        .join("last-good")
        .join(file.file_name().unwrap_or_default())
}

/// `file` was read and understood: this text is the one to go back to.
pub fn keep(file: &Path, text: &str) {
    if KEEP.load(Ordering::Relaxed) {
        keep_in(&copy_of(file), text);
    }
}

fn keep_in(copy: &Path, text: &str) {
    if std::fs::read(copy).is_ok_and(|old| old == text.as_bytes()) {
        return;
    }
    if let Some(dir) = copy.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = crate::util::write_durable(copy, text) {
        tracing::warn!("no copy kept of {}: {e}", copy.display());
    }
}

/// What `file` last said when it still worked.
pub fn last<T: DeserializeOwned>(file: &Path) -> Option<T> {
    let text = std::fs::read_to_string(copy_of(file)).ok()?;
    let value = toml::from_str(&text).ok()?;
    tracing::warn!("using the last {} that worked", file.display());
    Some(value)
}

/// The settings files that are there but don't work.
fn damaged() -> Vec<PathBuf> {
    fn bad<T: DeserializeOwned>(file: &Path) -> bool {
        match std::fs::read_to_string(file) {
            Ok(text) => toml::from_str::<T>(&text).is_err(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }
    let (config, pins, zones) = (
        crate::paths::config_file(),
        crate::pins::path(),
        crate::zones::file(),
    );
    let mut out = Vec::new();
    if bad::<crate::config::Config>(&config) {
        out.push(config);
    }
    if bad::<crate::pins::Pins>(&pins) {
        out.push(pins);
    }
    if bad::<crate::zones::Store>(&zones) {
        out.push(zones);
    }
    out
}

/// Whether there is something to say about them that wasn't said yet.
pub fn has_to_talk() -> bool {
    !TOLD.with(Cell::get) && !damaged().is_empty()
}

/// Says on a card which files don't work and offers to put the last ones back.
pub fn talk() {
    let files = damaged();
    if files.is_empty() {
        return;
    }
    let names: Vec<_> = files
        .iter()
        .filter_map(|f| f.file_name())
        .map(|n| n.to_string_lossy())
        .collect();
    let (names, many) = (names.join(" and "), files.len() > 1);
    let is = if many { "don't" } else { "doesn't" };
    let it = if many { "them" } else { "it" };
    let shown = if files.iter().all(|f| copy_of(f).exists()) {
        crate::card::show(
            "Some of your settings can't be read",
            &format!("{names} {is} work, maybe after a power cut or because of a typo. Beckon uses the last settings that worked, and can't save changes until {it} can be read again. Restore puts those back and keeps a copy of the file as it is."),
            &["Restore", "Open the folder"],
            |which| match which {
                Some(0) => restore(),
                Some(_) => open_folder(),
                None => {}
            },
        )
    } else {
        crate::card::show(
            "Some of your settings can't be read",
            &format!("{names} {is} work, maybe after a power cut or because of a typo. Beckon uses its standard settings there, and can't save changes until {it} can be read again."),
            &["Open the folder"],
            |which| {
                if which.is_some() {
                    open_folder();
                }
            },
        )
    };
    if shown {
        TOLD.with(|t| t.set(true));
    }
}

fn open_folder() {
    crate::apps::open(&crate::paths::config_dir().to_string_lossy());
}

/// Puts the last working files back. Beckon then reads them like any change.
fn restore() {
    for file in damaged() {
        match put_back(&copy_of(&file), &file) {
            Ok(()) => tracing::info!("{} restored", file.display()),
            Err(e) => {
                tracing::error!("{} not restored: {e}", file.display());
                crate::install::show_message(&format!(
                    "{} could not be restored: {e}",
                    file.display()
                ));
            }
        }
    }
}

fn put_back(copy: &Path, file: &Path) -> std::io::Result<()> {
    let text = std::fs::read(copy)?;
    let mut aside = file.as_os_str().to_owned();
    aside.push(".damaged");
    std::fs::copy(file, PathBuf::from(aside))?;
    crate::util::write_durable(file, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_the_last_good_file_back() {
        let dir = std::env::temp_dir().join(format!("beckon-good-{}", std::process::id()));
        let (file, copy) = (dir.join("a.toml"), dir.join("last").join("a.toml"));
        std::fs::create_dir_all(&dir).unwrap();
        keep_in(&copy, "x = 1\n");
        keep_in(&copy, "x = 2\n");
        // As a power cut leaves it: the right size, but nothing in it.
        std::fs::write(&file, [0u8; 6]).unwrap();
        put_back(&copy, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x = 2\n");
        assert_eq!(std::fs::read(dir.join("a.toml.damaged")).unwrap(), [0; 6]);
        // No temporary files stay behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
