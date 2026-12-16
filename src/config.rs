//! User settings in `%APPDATA%\Beckon\config.toml`, hot reloaded on save.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub hotkeys: Hotkeys,
    pub mouse: Mouse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// Hide the Windows taskbar and take its place. Set to false to keep it.
    pub replace_taskbar: bool,
    /// Restart Beckon automatically after a crash (at most 3 times in 5 minutes).
    pub restart_after_crash: bool,
}

/// Hotkeys as text, for example "Alt+Shift+W". An empty string disables one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkeys {
    pub menu: String,
    pub windows: String,
    pub quick_settings: String,
    pub apps: String,
    pub layout: String,
    /// Brings the Windows taskbar back and pauses Beckon. Press again to resume.
    pub escape_hatch: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Mouse {
    /// Double-click the mouse wheel to open the menu at the cursor.
    pub wheel_double_click: bool,
    /// While dragging a window with the left button, click right to show zones.
    pub zone_right_click: bool,
}

impl Default for General {
    fn default() -> Self {
        General {
            replace_taskbar: true,
            restart_after_crash: true,
        }
    }
}

impl Default for Hotkeys {
    fn default() -> Self {
        Hotkeys {
            menu: "Alt+`".into(),
            windows: "Alt+Shift+W".into(),
            quick_settings: "Alt+Shift+Q".into(),
            apps: "Alt+Shift+A".into(),
            layout: "Alt+Shift+L".into(),
            escape_hatch: "Ctrl+Alt+Shift+B".into(),
        }
    }
}

impl Default for Mouse {
    fn default() -> Self {
        Mouse {
            wheel_double_click: true,
            zone_right_click: true,
        }
    }
}

const HEADER: &str = "# Beckon settings. Saved changes apply right away.\n\
# Hotkeys look like \"Ctrl+Alt+K\" or \"Alt+Shift+F2\"; an empty string turns one off.\n\n";

impl Config {
    /// Loads the config, writing the defaults on first run. A broken file is
    /// logged and the previous (or default) settings stay in effect.
    pub fn load() -> Result<Config, String> {
        let path = crate::paths::config_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match toml::to_string_pretty(&cfg) {
                    Ok(body) => {
                        if let Err(e) = std::fs::write(&path, format!("{HEADER}{body}")) {
                            tracing::warn!("could not write default config: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("could not serialize default config: {e}"),
                }
                Ok(cfg)
            }
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.hotkeys.windows, "Alt+Shift+W");
        assert!(back.mouse.wheel_double_click);
    }

    #[test]
    fn partial_file_uses_defaults() {
        let cfg: Config = toml::from_str("[general]\nreplace_taskbar = false\n").unwrap();
        assert!(!cfg.general.replace_taskbar);
        assert_eq!(cfg.hotkeys.menu, "Alt+`");
    }
}
