#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Beckon: a Windows 11 taskbar replacement with a cursor-summoned menu.

#[cfg(not(windows))]
compile_error!("Beckon only builds for Windows targets.");

mod aim;
mod aimp;
mod alttab;
mod anim;
mod app;
mod appbars;
mod appgroup;
mod apprules;
mod apps;
mod ask;
mod audio;
mod audiowatch;
mod backup;
mod badges;
mod badgestore;
mod bar;
mod battery;
mod bt;
mod calc;
mod calendar;
mod card;
mod clipboard;
mod config;
mod cpltasks;
mod crash;
mod desktop;
mod dnd;
mod drag;
mod find;
mod folders;
mod footer;
mod gamemode;
mod gear;
mod glide;
mod good;
mod guard;
mod hooked;
mod hooks;
mod hotkey;
mod icons;
mod install;
mod joint;
mod jumplist;
mod launchedby;
mod layout;
mod learn;
mod logging;
mod media;
mod menu;
mod mixer;
mod monitors;
mod mouse;
mod notes;
mod notestore;
mod notify;
mod osd;
mod overlay;
mod panel;
mod paths;
mod perf;
mod pins;
mod popup;
mod preview;
mod privacy;
mod profiles;
mod qnotes;
mod quiet;
mod rank;
mod render;
mod report;
mod scrollbar;
mod search;
mod settings;
mod shell;
mod shellkeys;
mod snapshot;
mod start;
mod startmenu;
mod startup;
mod startwin;
mod state;
mod stats;
mod system;
mod taskbar;
mod textbox;
mod textfield;
mod theme;
mod thumbbar;
mod toasts;
mod toggles;
mod trail;
mod tray;
mod trayui;
mod trial;
mod update;
mod user;
mod util;
mod vdesk;
mod welcome;
mod wifi;
mod winkey;
mod winlist;
mod zoned;
mod zonekeys;
mod zones;

use std::process::ExitCode;

enum Mode {
    Normal,
    Guard {
        pid: u32,
        hwnd: isize,
        shell: bool,
        startup: bool,
    },
    Shell {
        session: bool,
        /// With `session`: a restart in a sign-in whose startup apps are
        /// Beckon's to start, if that hasn't happened yet.
        startup: bool,
    },
    ShellNow,
    ShellOn,
    ShellOff,
    Explorer,
    ExplorerHelper {
        pid: u32,
        restart: bool,
    },
    Desktop {
        pid: u32,
    },
    Restore,
    Quit,
    Install,
    Update,
    SelfUpdate {
        quiet: bool,
        /// Started in place of an installed Beckon that waits; true: the shell.
        at_start: Option<bool>,
    },
    UpdateWatch {
        registering: bool,
    },
    Version,
    Uninstall {
        quiet: bool,
    },
    Apps {
        out: Option<String>,
    },
    Report {
        file: Option<String>,
        hide_apps: bool,
    },
    Help,
}

fn number<T: std::str::FromStr>(args: &[String], i: usize, missing: &str) -> Result<T, String> {
    let n = args.get(i).and_then(|s| s.parse().ok());
    n.ok_or_else(|| missing.to_string())
}

/// Ends the process now, not through the normal exit.
fn end_now(code: u32) {
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code) };
}

fn parse_args() -> Result<Mode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => Ok(Mode::Normal),
        Some("--guard") => {
            let pid = number(&args, 1, "--guard needs a pid")?;
            let hwnd = number(&args, 2, "--guard needs a window handle")?;
            let shell = args.get(3).is_some_and(|s| s == "shell");
            let startup = args.iter().any(|s| s == shell::STARTUP_ARG);
            Ok(Mode::Guard {
                pid,
                hwnd,
                shell,
                startup,
            })
        }
        Some("--shell") => Ok(Mode::Shell {
            session: args.get(1).is_some_and(|s| s == "--session"),
            startup: args.iter().any(|s| s == shell::STARTUP_ARG),
        }),
        Some("--shell-now") => Ok(Mode::ShellNow),
        Some("--shell-on") => Ok(Mode::ShellOn),
        Some("--shell-off") => Ok(Mode::ShellOff),
        Some("--explorer") => Ok(Mode::Explorer),
        Some("--explorer-helper") => {
            let pid = number(&args, 1, "--explorer-helper needs a pid")?;
            let restart = args.get(2).is_some_and(|s| s == "1");
            Ok(Mode::ExplorerHelper { pid, restart })
        }
        Some("--desktop") => Ok(Mode::Desktop {
            pid: number(&args, 1, "--desktop needs a pid")?,
        }),
        Some("--restore") => Ok(Mode::Restore),
        Some("--quit") => Ok(Mode::Quit),
        Some("--install") => Ok(Mode::Install),
        Some("--update") if args[1..].iter().any(|a| a == "--checked") => Ok(Mode::SelfUpdate {
            quiet: args.iter().any(|a| a == "--quiet"),
            at_start: args
                .iter()
                .position(|a| a == "--at-start")
                .map(|i| args.get(i + 1).is_some_and(|a| a == "shell")),
        }),
        Some("--update") => Ok(Mode::Update),
        Some(trial::WATCH_ARG) => Ok(Mode::UpdateWatch {
            registering: args.get(1).is_some_and(|a| a == trial::REGISTERING_ARG),
        }),
        Some("--version") => Ok(Mode::Version),
        Some("--uninstall") => Ok(Mode::Uninstall {
            quiet: args[1..].iter().any(|a| a == "--quiet"),
        }),
        Some("--apps") => Ok(Mode::Apps {
            out: args.get(1).cloned(),
        }),
        Some("--report") => Ok(Mode::Report {
            file: args[1..].iter().find(|a| !a.starts_with("--")).cloned(),
            hide_apps: args[1..].iter().any(|a| a == "--hide-apps"),
        }),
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
  beckon --version   Print the version
  beckon --uninstall Remove Beckon, bring the Windows taskbar back
  beckon --shell-now Close Explorer and run Beckon as the shell until sign-out
  beckon --explorer  Bring Explorer back as the shell
  beckon --shell-on  Start Beckon instead of Explorer at every sign-in
  beckon --shell-off Go back to Explorer at sign-in
  beckon --shell     Run as the shell (what Windows starts at sign-in in shell mode)
  beckon --apps [file]  Write which app each pin and open window belongs to
                     (default beckon-apps.txt in the current folder)
  beckon --report [file] [--hide-apps]
                     Write a problem report to read and send to someone who
                     can help (default beckon-report.txt in your user folder)
";

fn main() -> ExitCode {
    stats::begin();
    stats::name_thread("ui");
    let mode = match parse_args() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}\n\n{HELP}");
            return ExitCode::from(2);
        }
    };

    // Take the current folder out of the DLL search order (Beckon is often
    // started from wherever the user was).
    unsafe {
        let _ = windows::Win32::System::LibraryLoader::SetDllDirectoryW(windows::core::w!(""));
    }
    util::enable_per_monitor_dpi();

    match mode {
        Mode::Apps { out } => {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
            }
            let path = out.unwrap_or_else(|| "beckon-apps.txt".into());
            match std::fs::write(&path, appgroup::explain()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            }
        }
        Mode::Report { file, hide_apps } => {
            if report::command(file, hide_apps) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Mode::Help => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Mode::Desktop { pid } => {
            let _log = logging::init("desktop");
            let code = match desktop::window::run(pid) {
                Ok(()) => 0,
                Err(e) => {
                    tracing::error!("desktop: {e}");
                    1
                }
            };
            drop(_log);
            // Not the normal exit: unloading every program's menu add-ons
            // takes seconds, and any of them can hang there.
            end_now(code);
            ExitCode::FAILURE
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
        Mode::Guard {
            pid,
            hwnd,
            shell,
            startup,
        } => {
            let _log = logging::init("guard");
            if startup {
                shell::set_run_startup();
            }
            if shell {
                shell::set_active();
            }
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
        Mode::SelfUpdate { quiet, at_start } => {
            let _log = logging::init("install");
            match install::self_update(at_start) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!("update failed: {e}");
                    if !quiet {
                        install::show_message(&format!("Beckon could not update: {e}"));
                    }
                    ExitCode::FAILURE
                }
            }
        }
        Mode::UpdateWatch { registering } => {
            let _log = logging::init("install");
            trial::watch(registering);
            ExitCode::SUCCESS
        }
        Mode::Version => {
            println!("Beckon {}", report::BUILD);
            ExitCode::SUCCESS
        }
        Mode::Uninstall { quiet } => {
            let _log = logging::init("install");
            install::uninstall(quiet);
            ExitCode::SUCCESS
        }
        Mode::ShellNow => {
            let _log = logging::init("cli");
            shell::try_now();
            ExitCode::SUCCESS
        }
        Mode::ShellOn | Mode::ShellOff => {
            let _log = logging::init("cli");
            install::toggle_shell_at_sign_in(matches!(mode, Mode::ShellOn));
            ExitCode::SUCCESS
        }
        Mode::Explorer => {
            let _log = logging::init("cli");
            shell::request_explorer();
            ExitCode::SUCCESS
        }
        Mode::ExplorerHelper { pid, restart } => {
            let _log = logging::init("cli");
            shell::explorer_helper(pid, restart);
            ExitCode::SUCCESS
        }
        Mode::Normal | Mode::Shell { .. } => {
            let _log = logging::init("beckon");
            if install::running_installed() {
                let (shell, session) = match mode {
                    Mode::Shell { session, .. } => (true, session),
                    _ => (false, false),
                };
                if trial::on_start(shell) {
                    return ExitCode::SUCCESS; // the previous version runs instead
                }
                install::remove_old_copies();
                if !session && update::install_at_start(shell) {
                    return ExitCode::SUCCESS; // the new version runs instead
                }
            }
            if let Mode::Shell { session, startup } = mode {
                tracing::info!(session, "starting as the shell");
                if session {
                    shell::clear_handed_back();
                } else if shell::yield_to_explorer() {
                    return ExitCode::FAILURE;
                }
                if !session && !shell::sign_in_check() {
                    return ExitCode::SUCCESS; // Explorer took over this sign-in
                }
                shell::set_active();
                if !session || startup {
                    shell::set_run_startup();
                }
                shell::prepare();
            } else if install::offer_on_first_run() {
                return ExitCode::SUCCESS;
            }
            let code = match app::run() {
                Ok(()) => 0,
                Err(e) => {
                    tracing::error!("Beckon stopped with an error: {e:#}");
                    if shell::active() {
                        // It never came up, so no guard does this.
                        shell::give_back_after_exit();
                    }
                    1
                }
            };
            // Everything is saved and the taskbar is back. End the process now
            // rather than through the normal exit, which releases COM objects
            // (audio sessions, shell interfaces) held by thread-locals while
            // Windows tears the process down and can hang there for good.
            tracing::info!("exiting");
            drop(_log);
            end_now(code);
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
