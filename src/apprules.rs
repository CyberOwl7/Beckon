//! App sound rules: when an app opens its sound, mute it, set its volume or
//! send it to a chosen device. Kept in `%APPDATA%\Beckon\app_rules.toml`,
//! made from the mixer ("Always do this") and listed on the App rules page.
//!
//! Beckon looks at the apps with sound every two seconds and applies a rule
//! once to each new process of the app (apps already running when Beckon
//! starts are left as they are).

use std::cell::RefCell;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// The program's path, lower case (or just its file name, e.g. "spotify.exe").
    pub app: String,
    /// Shown in Settings.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    /// 0 to 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u32>,
    /// Output device id to play on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
}

impl Rule {
    /// "Muted, 40%, plays on Speakers".
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        match self.mute {
            Some(true) => parts.push("Muted".to_string()),
            Some(false) => parts.push("Unmuted".to_string()),
            None => {}
        }
        if let Some(v) = self.volume {
            parts.push(format!("{v}%"));
        }
        if self.device.is_some() {
            parts.push(format!(
                "plays on {}",
                self.device_name.as_deref().unwrap_or("another device")
            ));
        }
        if parts.is_empty() {
            "Does nothing".into()
        } else {
            parts.join(", ")
        }
    }

    fn matches(&self, key: &str) -> bool {
        let a = self.app.to_lowercase();
        if a.is_empty() {
            return false;
        }
        if a.contains('\\') {
            a == key
        } else {
            key.rsplit('\\').next() == Some(a.as_str())
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RuleFile {
    rules: Vec<Rule>,
}

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("app_rules.toml")
}

thread_local! {
    static RULES: RefCell<Option<Vec<Rule>>> = const { RefCell::new(None) };
    /// Processes already seen, so a rule applies once per process.
    static SEEN: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
    static PRIMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Session generation at the last scan.
    static TICK_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn rules() -> Vec<Rule> {
    RULES.with(|r| {
        r.borrow_mut()
            .get_or_insert_with(|| {
                std::fs::read_to_string(path())
                    .ok()
                    .and_then(|t| toml::from_str::<RuleFile>(&t).ok())
                    .map(|f| f.rules)
                    .unwrap_or_default()
            })
            .clone()
    })
}

/// Re-reads the file on next use (after an edit in Settings or by hand).
pub fn reload() {
    RULES.with(|r| *r.borrow_mut() = None);
}

pub fn save(list: Vec<Rule>) {
    let text = toml::to_string_pretty(&RuleFile {
        rules: list.clone(),
    })
    .unwrap_or_default();
    let body = format!(
        "# Beckon app sound rules: applied when an app opens its sound.\n\
         # app = program path or file name; mute = true/false; volume = 0-100; device = output device id.\n\n{text}"
    );
    // A file with a typo reads as no rules: don't overwrite it with that.
    if let Ok(old) = std::fs::read_to_string(path()) {
        if let Err(e) = toml::from_str::<RuleFile>(&old) {
            tracing::error!("app_rules.toml has an error, not overwriting it: {e}");
            return;
        }
    }
    if let Err(e) = crate::util::write_atomic(&path(), body) {
        tracing::error!("app rules not saved: {e}");
    }
    RULES.with(|r| *r.borrow_mut() = Some(list));
}

/// Changes (or adds) the rule for the app with `key`; a rule left doing
/// nothing is removed.
pub fn edit(key: &str, name: &str, f: impl FnOnce(&mut Rule)) {
    let mut list = rules();
    let i = match list.iter().position(|r| r.matches(key)) {
        Some(i) => i,
        None => {
            list.push(Rule {
                app: key.to_lowercase(),
                name: name.to_string(),
                ..Default::default()
            });
            list.len() - 1
        }
    };
    f(&mut list[i]);
    let r = &list[i];
    if r.mute.is_none() && r.volume.is_none() && r.device.is_none() {
        list.remove(i);
    }
    save(list);
}

pub fn remove(i: usize) {
    let mut list = rules();
    if i < list.len() {
        list.remove(i);
        save(list);
    }
}

/// The rule for the app with `key`, if any.
pub fn for_app(key: &str) -> Option<Rule> {
    rules().into_iter().find(|r| r.matches(key))
}

/// Called every two seconds: applies rules to apps that opened their sound since.
pub fn tick() {
    let list = rules();
    if list.is_empty() {
        // Nothing to apply. When the first rule appears, the apps running at
        // that moment are only recorded, so the rule hits new processes only.
        PRIMED.with(|p| p.set(false));
        SEEN.with(|s| s.borrow_mut().clear());
        return;
    }
    // New processes only show up as new audio sessions: with change
    // notifications, skip the device scan while no session appeared.
    let gen = crate::audiowatch::sessions_gen();
    if crate::audiowatch::live()
        && PRIMED.with(|p| p.get())
        && TICK_GEN.with(|g| g.replace(gen)) == gen
    {
        return;
    }
    let first = !PRIMED.with(|p| p.replace(true));
    let mut present: HashSet<u32> = HashSet::new();
    for dev in crate::audio::devices(true) {
        for app in &dev.apps {
            present.extend(app.pids.iter().copied());
            if app.system {
                continue;
            }
            let new: Vec<u32> = SEEN.with(|s| {
                let mut s = s.borrow_mut();
                app.pids.iter().copied().filter(|p| s.insert(*p)).collect()
            });
            if new.is_empty() || first {
                continue;
            }
            let Some(rule) = list.iter().find(|r| r.matches(&app.key)) else {
                continue;
            };
            tracing::info!(app = %app.key, rule = %rule.describe(), "app rule applied");
            if let Some(m) = rule.mute {
                app.set_muted_for(&new, m);
            }
            if let Some(v) = rule.volume {
                app.set_volume_for(&new, v.min(100) as f32 / 100.0);
            }
            if let Some(id) = &rule.device {
                if crate::audio::can_route_apps() && !id.eq_ignore_ascii_case(&dev.id) {
                    crate::audio::route_app(&new, Some(id));
                }
            }
        }
    }
    // Forget processes whose sound is gone, so the set doesn't grow forever
    // and a reused process id counts as new.
    SEEN.with(|s| s.borrow_mut().retain(|p| present.contains(p)));
}
