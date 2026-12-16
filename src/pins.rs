//! Pinned shortcuts for the start menu (and, later, the bar), kept in
//! `%APPDATA%\Beckon\pins.toml`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    /// Label shown under the icon.
    pub name: String,
    /// What opens: a file, folder, shortcut, URL, or `shell:AppsFolder\<app id>`.
    pub target: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pins {
    /// Start menu grid, in order.
    pub start: Vec<Pin>,
}

const HEADER: &str =
    "# Beckon pins. Edit here or in the start menu; changes apply next time it opens.\n\n";

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("pins.toml")
}

impl Pins {
    /// Loads pins, writing a few useful defaults on first run.
    pub fn load() -> Pins {
        match std::fs::read_to_string(path()) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::error!("pins.toml not read: {e}");
                Pins::default()
            }),
            Err(_) => {
                let pins = Pins::defaults();
                pins.save();
                pins
            }
        }
    }

    fn defaults() -> Pins {
        Pins {
            start: vec![
                Pin {
                    name: "File Explorer".into(),
                    target: "shell:AppsFolder\\Microsoft.Windows.Explorer".into(),
                },
                Pin {
                    name: "Settings".into(),
                    target: "shell:AppsFolder\\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel".into(),
                },
            ],
        }
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match toml::to_string_pretty(self) {
            Ok(body) => {
                if let Err(e) = std::fs::write(&p, format!("{HEADER}{body}")) {
                    tracing::error!("could not save pins: {e}");
                }
            }
            Err(e) => tracing::error!("could not serialize pins: {e}"),
        }
    }

    pub fn is_start_pinned(&self, target: &str) -> bool {
        self.start
            .iter()
            .any(|p| p.target.eq_ignore_ascii_case(target))
    }

    /// Adds to the start grid unless it is already there. Returns true if added.
    pub fn add_start(&mut self, pin: Pin) -> bool {
        if self.is_start_pinned(&pin.target) {
            return false;
        }
        self.start.push(pin);
        true
    }

    pub fn remove_start(&mut self, target: &str) {
        self.start
            .retain(|p| !p.target.eq_ignore_ascii_case(target));
    }
}

/// Pin for an installed app.
pub fn for_app(app: &crate::apps::App) -> Pin {
    Pin {
        name: app.name.clone(),
        target: app_target(&app.id),
    }
}

pub fn app_target(id: &str) -> String {
    format!("shell:AppsFolder\\{id}")
}

/// Pin for a dropped or chosen file, folder or shortcut.
pub fn for_path(path: &str) -> Pin {
    let p = std::path::Path::new(path);
    let ext = p
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name = if matches!(ext.as_str(), "lnk" | "url" | "exe" | "appref-ms") {
        p.file_stem()
    } else {
        p.file_name()
    }
    .map(|n| n.to_string_lossy().into_owned())
    .unwrap_or_else(|| path.to_string());
    Pin {
        name,
        target: path.to_string(),
    }
}

/// Opens a pin's target.
pub fn launch(pin: &Pin) {
    crate::apps::open(&pin.target);
}

/// Whether a target is a web address (drawn with a globe, no shell icon).
pub fn is_url(target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://")
}

/// Adds `path` to the start menu pins and saves (used by drops on the Beckon button).
pub fn pin_paths_to_start(paths: &[String]) -> usize {
    let mut pins = Pins::load();
    let added = paths.iter().filter(|p| pins.add_start(for_path(p))).count();
    if added > 0 {
        pins.save();
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_paths() {
        assert_eq!(for_path(r"C:\x\Firefox.lnk").name, "Firefox");
        assert_eq!(for_path(r"C:\x\notes.txt").name, "notes.txt");
        assert_eq!(for_path(r"C:\Projects").name, "Projects");
    }

    #[test]
    fn round_trip_and_dedupe() {
        let mut p = Pins::default();
        assert!(p.add_start(for_path(r"C:\a.txt")));
        assert!(!p.add_start(for_path(r"c:\A.TXT")));
        let back: Pins = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back.start, p.start);
    }
}
