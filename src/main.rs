#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Beckon: a Windows 11 taskbar replacement with a cursor-summoned menu.

#[cfg(not(windows))]
compile_error!("Beckon only builds for Windows targets.");

mod app;
mod apps;
mod bar;
mod config;
mod crash;
mod folders;
mod guard;
mod hotkey;
mod icons;
mod layout;
mod logging;
mod menu;
mod monitors;
mod mouse;
mod notes;
mod notify;
mod overlay;
mod paths;
mod pins;
mod render;
mod search;
mod settings;
mod start;
mod state;
mod system;
mod taskbar;
mod theme;
mod tray;
mod trayui;
mod user;
mod util;
mod winkey;
mod winlist;
mod zones;

use std::process::ExitCode;

enum Mode {
    Normal,
    Guard { pid: u32, hwnd: isize },
    Restore,
    Quit,
    Help,
}

fn parse_args() -> Result<Mode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => Ok(Mode::Normal),
        Some("--guard") => {
            let pid = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or("--guard needs a pid")?;
            let hwnd = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .ok_or("--guard needs a window handle")?;
            Ok(Mode::Guard { pid, hwnd })
        }
        Some("--restore") => Ok(Mode::Restore),
        Some("--quit") => Ok(Mode::Quit),
        Some("--help") | Some("-h") | Some("/?") => Ok(Mode::Help),
        Some(other) => Err(format!("unknown argument: {other}")),
    }
}

const HELP: &str = "Beckon - taskbar replacement

USAGE:
  beckon             Start Beckon (replaces the taskbar)
  beckon --restore   Bring the Windows taskbar back and pause Beckon
  beckon --quit      Quit a running Beckon cleanly
";

fn main() -> ExitCode {
    let mode = match parse_args() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };

    util::enable_per_monitor_dpi();

    match mode {
        Mode::Help => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Mode::Restore => {
            let _log = logging::init("cli");
            app::request_restore();
            ExitCode::SUCCESS
        }
        Mode::Quit => {
            let _log = logging::init("cli");
            app::request_quit();
            ExitCode::SUCCESS
        }
        Mode::Guard { pid, hwnd } => {
            let _log = logging::init("guard");
            guard::run(pid, hwnd);
            ExitCode::SUCCESS
        }
        Mode::Normal => {
            let _log = logging::init("beckon");
            match app::run() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!("Beckon stopped with an error: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
