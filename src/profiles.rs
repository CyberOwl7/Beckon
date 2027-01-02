//! Profiles (e.g. "Gaming", "Work"): a saved set of bar settings, game-mode
//! options, volume, default output and input devices, and app sound rules.
//! Switching to one applies all of it at once.
//!
//! Each profile is a file in `%APPDATA%\Beckon\profiles\`. The bar and game
//! settings are written into config.toml (Beckon picks the change up like any
//! other edit); sound is set directly.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    /// Optional hotkey that switches to it, e.g. "Ctrl+Alt+1".
    pub hotkey: String,
    /// Master volume, 0 to 100.
    pub volume: Option<u32>,
    pub output: Option<String>,
    pub output_name: Option<String>,
    pub input: Option<String>,
    pub input_name: Option<String>,
    pub rules: Option<Vec<crate::apprules::Rule>>,
    /// Config sections to restore: `bar` (whole), `theme` (whole), and the
    /// game-mode keys of `general`.
    pub config: toml::Table,
    /// The file it came from (not saved).
    #[serde(skip)]
    pub file: std::path::PathBuf,
}

impl Profile {
    /// One line for Settings: what switching to it changes.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.config.contains_key("bar") {
            parts.push("bar layout".to_string());
        }
        if self.config.contains_key("theme") {
            parts.push("theme".to_string());
        }
        if self.config.contains_key("general") {
            parts.push("game mode".to_string());
        }
        if let Some(v) = self.volume {
            parts.push(format!("volume {v}%"));
        }
        if let Some(n) = &self.output_name {
            parts.push(format!("output {n}"));
        }
        if let Some(n) = &self.input_name {
            parts.push(format!("input {n}"));
        }
        if let Some(r) = &self.rules {
            parts.push(format!("{} app rules", r.len()));
        }
        parts.join(", ")
    }
}

fn dir() -> std::path::PathBuf {
    crate::paths::config_dir().join("profiles")
}

fn active_file() -> std::path::PathBuf {
    dir().join("active.txt")
}

/// Whether `problem` with this file is another than the last time it was read.
/// The list is read again and again, and one line in the log says it all.
fn new_problem(file: &std::path::Path, problem: Option<&str>) -> bool {
    static KNOWN: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    match problem {
        Some(p) if known.get(file).is_some_and(|k| k == p) => false,
        Some(p) => {
            known.insert(file.into(), p.into());
            true
        }
        None => {
            known.remove(file);
            false
        }
    }
}

/// All profiles, A to Z.
pub fn list() -> Vec<Profile> {
    let mut out: Vec<Profile> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path()).ok()?;
            let read = toml::from_str(&text);
            let problem = read.as_ref().err().map(ToString::to_string);
            if new_problem(&e.path(), problem.as_deref()) {
                tracing::error!(file = %e.path().display(), "profile not read: {}", problem.unwrap_or_default());
            }
            let mut p: Profile = read.ok()?;
            if p.name.is_empty() {
                p.name = e.path().file_stem()?.to_string_lossy().into_owned();
            }
            p.file = e.path();
            Some(p)
        })
        .collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// The name of the profile switched to last.
pub fn active() -> Option<String> {
    std::fs::read_to_string(active_file())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn file_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}.toml", safe.trim())
}

fn write(p: &Profile) -> bool {
    let _ = std::fs::create_dir_all(dir());
    let text = match toml::to_string_pretty(p) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("profile not saved: {e}");
            return false;
        }
    };
    let body = format!("# Beckon profile. Switch to it from quick settings, the Beckon button menu or its hotkey.\n\n{text}");
    let path = if p.file.as_os_str().is_empty() {
        dir().join(file_name(&p.name))
    } else {
        p.file.clone()
    };
    match crate::util::write_durable(&path, body) {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("profile not saved: {e}");
            false
        }
    }
}

pub fn find(name: &str) -> Option<Profile> {
    list().into_iter().find(|p| p.name == name)
}

/// Captures the current setup as a profile named `name` (replacing one with
/// that name, keeping its hotkey). Returns the name used.
pub fn save_current(name: Option<&str>) -> Option<String> {
    let existing = list();
    let name = match name {
        Some(n) => n.to_string(),
        // A free name whose file doesn't exist either (hand-made files).
        None => (1..).map(|i| format!("Profile {i}")).find(|n| {
            !existing.iter().any(|p| p.name.eq_ignore_ascii_case(n))
                && !dir().join(file_name(n)).exists()
        })?,
    };
    let old = existing
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(&name));
    let cfg = crate::config::Config::load().ok()?;
    let mut table = toml::Table::new();
    if let Ok(t) = toml::Table::try_from(&cfg.bar) {
        table.insert("bar".into(), t.into());
    }
    let mut general = toml::Table::try_from(&cfg.general).unwrap_or_default();
    general.retain(|k, _| {
        matches!(
            k,
            "hide_in_fullscreen" | "middle_click_in_games" | "quiet_while_gaming"
        )
    });
    table.insert("general".into(), general.into());
    // A [theme] section, when there is one, goes along as written.
    if let Ok(raw) = std::fs::read_to_string(crate::paths::config_file()) {
        if let Ok(doc) = toml::from_str::<toml::Table>(&raw) {
            if let Some(t) = doc.get("theme") {
                table.insert("theme".into(), t.clone());
            }
        }
    }
    // Without one, the defaults: switching to this profile then undoes a
    // custom theme another profile set.
    if !table.contains_key("theme") {
        if let Ok(t) = toml::Table::try_from(&cfg.theme) {
            table.insert("theme".into(), t.into());
        }
    }
    let out = crate::audio::endpoints(false)
        .into_iter()
        .find(|e| e.default);
    let inp = crate::audio::endpoints(true)
        .into_iter()
        .find(|e| e.default);
    let p = Profile {
        name: name.clone(),
        hotkey: old.as_ref().map(|o| o.hotkey.clone()).unwrap_or_default(),
        volume: crate::audio::master().map(|(v, _)| v),
        output_name: out.as_ref().map(|e| e.name.clone()),
        output: out.map(|e| e.id),
        input_name: inp.as_ref().map(|e| e.name.clone()),
        input: inp.map(|e| e.id),
        rules: Some(crate::apprules::rules()),
        config: table,
        file: old.map(|o| o.file).unwrap_or_default(),
    };
    write(&p).then(|| {
        let _ = std::fs::write(active_file(), &name);
        crate::app::reapply_soon();
        name
    })
}

/// Switches to the profile named `name`.
pub fn apply(name: &str) {
    let Some(p) = find(name) else {
        return;
    };
    tracing::info!(profile = %p.name, "switching profile");
    if !p.config.is_empty() {
        write_config(&p.config);
    }
    let output = p
        .output
        .as_deref()
        .filter(|id| crate::audio::set_default(id));
    if let Some(id) = &p.input {
        crate::audio::set_default(id);
    }
    if let Some(v) = p.volume {
        // On the device itself: Windows may take a moment to switch, and the
        // volume would land on the one before.
        if !output.is_some_and(|id| crate::audio::set_device_volume(id, v)) {
            crate::audio::set_master(v);
        }
    }
    if let Some(r) = &p.rules {
        crate::apprules::save(r.clone());
    }
    let _ = std::fs::write(active_file(), &p.name);
    crate::app::reapply_soon();
}

/// Deletes a profile. Returns what brings it back.
pub fn delete(name: &str) -> impl FnOnce() {
    let mut gone = Vec::new();
    let mut remove = |file: std::path::PathBuf| {
        if let Ok(was) = std::fs::read(&file) {
            let _ = std::fs::remove_file(&file);
            gone.push((file, was));
        }
    };
    if let Some(p) = find(name) {
        remove(p.file);
    }
    if active().as_deref() == Some(name) {
        remove(active_file());
    }
    crate::app::reapply_soon();
    move || {
        for (file, was) in gone {
            // Not over one that was made since.
            if !file.exists() {
                let _ = crate::util::write_durable(&file, was);
            }
        }
        crate::app::reapply_soon();
    }
}

pub fn rename(old: &str, new: &str) {
    let new = new.trim();
    let all = list();
    let Some(mut p) = all.iter().find(|p| p.name == old).cloned() else {
        return;
    };
    // Windows file names ignore case, and names map to sanitized file names.
    let new_file = file_name(new).to_lowercase();
    let taken = all.iter().any(|o| {
        o.name != old
            && (o.name.eq_ignore_ascii_case(new)
                || o.file
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy().to_lowercase() == new_file))
    });
    let old_file = p.file.clone();
    let same_file = old_file
        .file_name()
        .is_some_and(|f| f.to_string_lossy().to_lowercase() == new_file);
    // A file that isn't in the list (it can't be read) is not overwritten.
    let in_the_way = !same_file && dir().join(&new_file).exists();
    if new.is_empty() || taken || in_the_way {
        return;
    }
    p.name = new.to_string();
    p.file = Default::default();
    if !write(&p) {
        return;
    }
    if !same_file {
        let _ = std::fs::remove_file(&old_file);
    }
    if active().as_deref() == Some(old) {
        let _ = std::fs::write(active_file(), new);
    }
    crate::app::reapply_soon();
}

pub fn set_hotkey(name: &str, hotkey: &str) {
    if let Some(mut p) = find(name) {
        p.hotkey = hotkey.to_string();
        write(&p);
        crate::app::reapply_soon();
    }
}

/// Writes the profile's sections into config.toml, keeping comments elsewhere.
fn write_config(sections: &toml::Table) {
    crate::config::edit_file(|doc| {
        for (key, value) in sections {
            let toml::Value::Table(t) = value else {
                continue;
            };
            let Ok(part) = toml::to_string(t)
                .unwrap_or_default()
                .parse::<toml_edit::DocumentMut>()
            else {
                continue;
            };
            if key == "general" {
                // Only the keys saved; the rest of [general] stays.
                if doc.get("general").is_none() {
                    doc.insert("general", toml_edit::Item::Table(toml_edit::Table::new()));
                }
                if let Some(g) = doc["general"].as_table_like_mut() {
                    for (k, v) in part.iter() {
                        g.insert(k, v.clone());
                    }
                }
            } else {
                doc.insert(key, toml_edit::Item::Table(part.as_table().clone()));
            }
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_file_is_named_once() {
        let (a, b) = (PathBuf::from("a.toml"), PathBuf::from("b.toml"));
        assert!(new_problem(&a, Some("line 1")));
        assert!(!new_problem(&a, Some("line 1")));
        assert!(new_problem(&b, Some("line 1")));
        // Still broken after an edit, then repaired, then broken again.
        assert!(new_problem(&a, Some("line 2")));
        assert!(!new_problem(&a, None));
        assert!(new_problem(&a, Some("line 2")));
    }
}
