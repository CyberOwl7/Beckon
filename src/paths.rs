//! Where Beckon keeps its files.

use std::path::PathBuf;

fn env_dir(var: &str) -> PathBuf {
    std::env::var_os(var)
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("Beckon")
}

/// Roaming settings folder: `%APPDATA%\Beckon`.
pub fn config_dir() -> PathBuf {
    env_dir("APPDATA")
}

/// `%APPDATA%\Beckon\config.toml`.
pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// Machine-local data folder: `%LOCALAPPDATA%\Beckon`.
pub fn data_dir() -> PathBuf {
    env_dir("LOCALAPPDATA")
}

/// `%LOCALAPPDATA%\Beckon\state.toml`, the crash-safety state file.
pub fn state_file() -> PathBuf {
    data_dir().join("state.toml")
}

/// `%LOCALAPPDATA%\Beckon\opened.toml`, what search learned (see `learn`).
pub fn opened_file() -> PathBuf {
    data_dir().join("opened.toml")
}

/// `%LOCALAPPDATA%\Beckon\badges.toml`, the app badges shown (see `badgestore`).
pub fn badges_file() -> PathBuf {
    data_dir().join("badges.toml")
}

/// `%LOCALAPPDATA%\Beckon\logs`.
pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}
