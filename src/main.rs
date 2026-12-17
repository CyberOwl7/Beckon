#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Beckon: a Windows 11 taskbar replacement with a cursor-summoned menu.

#[cfg(not(windows))]
compile_error!("Beckon only builds for Windows targets.");

mod alttab;
mod app;
mod appgroup;
mod apprules;
mod apps;
mod audio;
mod backup;
mod badges;
mod bar;
mod bt;
mod calc;
mod calendar;
mod clipboard;
mod config;
mod crash;
mod dnd;
mod find;
mod folders;
mod footer;
mod gamemode;
mod guard;
mod hotkey;
mod icons;
mod install;
mod jumplist;
mod layout;
mod logging;
mod media;
mod menu;
mod mixer;
mod monitors;
mod mouse;
mod notes;
mod notify;
mod osd;
mod overlay;
mod paths;
mod perf;
mod pins;
mod popup;
mod preview;
mod privacy;
mod profiles;
mod qnotes;
mod render;
mod search;
mod settings;
mod snapshot;
mod start;
mod state;
mod stats;
mod system;
mod taskbar;
mod textbox;
mod textfield;
mod theme;
mod thumbbar;
mod toggles;
mod tray;
mod trayui;
mod update;
mod user;
mod util;
mod vdesk;
mod winkey;
mod winlist;
mod zones;

use std::process::ExitCode;

enum Mode {
    Normal,
    Guard { pid: u32, hwnd: isize },
    Restore,
    Quit,
    Install,
    Update,
    Uninstall,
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
        Some("--install") => Ok(Mode::Install),
        Some("--update") => Ok(Mode::Update),
        Some("--uninstall") => Ok(Mode::Uninstall),
        Some("--help") | Some("-h") | Some("/?") => Ok(Mode::Help),
        Some(other) => Err(format!("unknown argument: {other}")),
    }
}

const HELP: &str = "Beckon - taskbar replacement

USAGE:
  beckon             Start Beckon (replaces the taskbar)
  beckon --restore   Bring the Windows taskbar back and pause Beckon
  beckon --quit      Quit a running Beckon cleanly
  beckon --install   Install (or update) Beckon for this account and start it
  beckon --update    Like --install, without the confirmation message
  beckon --uninstall Remove Beckon, bring the Windows taskbar back
";

fn main() -> ExitCode {
    stats::begin();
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
        Mode::Install => {
            let _log = logging::init("install");
            match install::install(false) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!("install failed: {e}");
                    install::show_error(&e);
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Update => {
            let _log = logging::init("install");
            match install::install(true) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!("update failed: {e}");
                    install::show_message(&format!("Beckon could not update: {e}"));
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Uninstall => {
            let _log = logging::init("install");
            install::uninstall();
            ExitCode::SUCCESS
        }
        Mode::Normal => {
            let _log = logging::init("beckon");
            if install::offer_on_first_run() {
                return ExitCode::SUCCESS;
            }
            let code = match app::run() {
                Ok(()) => 0,
                Err(e) => {
                    tracing::error!("Beckon stopped with an error: {e:#}");
                    1
                }
            };
            // Everything is saved and the taskbar is back. End the process now
            // rather than through the normal exit, which releases COM objects
            // (audio sessions, shell interfaces) held by thread-locals while
            // Windows tears the process down and can hang there for good.
            tracing::info!("exiting");
            drop(_log);
            unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    code,
                );
            }
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
