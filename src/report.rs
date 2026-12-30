//! "Report a problem": one readable text file about this Beckon and this PC,
//! for someone else to send along. Nothing is sent from here. What must never
//! be in it (window titles, notes, searches, notification text) is not read
//! in the first place; everything else goes through [`clean`].

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::core::{w, BOOL, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, PostMessageW, SM_REMOTESESSION,
};

use crate::util;
use clean::Cleaner;

pub mod clean;
pub mod window;

/// This build: version, commit and its date.
pub const BUILD: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("BECKON_COMMIT"), ")");

/// WM_BECKON_REPORT's wParam: leave app names out.
const HIDE_APPS: usize = 1;

/// Most log lines of Beckon itself, and of each of its helpers.
const LOG_LINES: usize = 400;
const HELPER_LINES: usize = 60;
/// How much of the end of a log file is read.
const LOG_TAIL: u64 = 512 * 1024;
/// How long `beckon --report` waits for the running Beckon.
const ANSWER_WITHIN: Duration = Duration::from_secs(8);
const WINDOWS_PER_MONITOR: usize = 40;

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// What went wrong, in the user's words. Goes in as typed.
    pub note: String,
    /// Number the apps instead of naming them.
    pub hide_apps: bool,
}

/// How this process stands to the Beckon the report is about.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    /// It is that Beckon, on its main thread.
    Inside,
    /// Another process looks from outside: no Beckon runs.
    NotRunning,
    /// The same, but it runs and doesn't answer.
    Silent,
}

/// The report of the running Beckon. Call on its main thread.
pub fn build(o: &Options) -> String {
    write_report(o, Side::Inside)
}

fn write_report(o: &Options, side: Side) -> String {
    let mut c = Cleaner::new(o.hide_apps);
    let mut s = String::from("Beckon problem report\n");
    let _ = writeln!(s, "Made {}, Beckon {BUILD}", crate::crash::utc_now());
    s.push_str(
        "Window titles, notes, searches and notification text are never in here.\n\
         <left out>, <path>, <user> and <pc> stand for something that was removed.\n",
    );
    s.push_str(match side {
        Side::Inside => "",
        Side::NotRunning => "\nBeckon was not running.\n",
        Side::Silent => "\nBeckon was running but did not answer (frozen, or an older version).\n",
    });
    if !o.note.trim().is_empty() {
        let _ = writeln!(s, "\n== What went wrong ==\n{}", o.note.trim());
    }
    let mut section = |title: &str, text: String| {
        if !text.is_empty() {
            let _ = write!(s, "\n== {title} ==\n{text}");
        }
    };
    section("PC", c.names(&pc()));
    section("Setup", setup(side != Side::NotRunning));
    if matches!(side, Side::Inside) {
        section("Beckon now", inside());
        section("Overlays", crate::hooked::explain(o.hide_apps));
        section("Bars", crate::bar::explain());
    }
    section("Settings that are not the default", settings());
    section("Startup apps", crate::startup::explain(&mut c));
    section("Screens and windows", screens(&mut c));
    if matches!(side, Side::Inside) {
        section("What happened last (UTC)", trail(&mut c));
    }
    section("Crashes", crashes(&mut c));
    section("Log", logs(&mut c));
    if matches!(side, Side::Inside) {
        section("Counters", c.names(&crate::stats::report()));
    }
    s
}

// ---------- The parts ----------

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

fn pc() -> String {
    let nt = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let text = |name| util::reg_string(HKEY_LOCAL_MACHINE, nt, name).unwrap_or("?".into());
    let mut s = format!(
        "Windows {} build {}.{}\n",
        text(w!("DisplayVersion")),
        text(w!("CurrentBuildNumber")),
        util::reg_dword(HKEY_LOCAL_MACHINE, nt, w!("UBR")).unwrap_or(0)
    );
    // From the registry: asking the driver could hang, which may be the problem.
    for i in 0..8 {
        let key = HSTRING::from(format!(
            "SYSTEM\\CurrentControlSet\\Control\\Class\\{{4d36e968-e325-11ce-bfc1-08002be10318}}\\{i:04}"
        ));
        let read = |name| util::reg_string(HKEY_LOCAL_MACHINE, &key, name);
        if let Some(card) = read(w!("DriverDesc")) {
            let _ = writeln!(
                s,
                "Graphics: {card}, driver {} ({})",
                read(w!("DriverVersion")).unwrap_or("?".into()),
                read(w!("DriverDate")).unwrap_or("?".into())
            );
        }
    }
    let _ = writeln!(
        s,
        "Remote session: {}, dark mode: {}, transparency effects: {}",
        yes(unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0),
        yes(crate::theme::system_is_dark()),
        yes(crate::theme::transparency_enabled())
    );
    s
}

fn setup(running: bool) -> String {
    let state = crate::state::State::load();
    let package = util::reg_string(
        HKEY_CURRENT_USER,
        w!("Software\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon"),
        w!("Shell"),
    );
    let dumps = std::fs::read_dir(crate::paths::data_dir().join("crashes"))
        .map_or(0, |d| d.flatten().count());
    let files = ["pins.toml", "zones.toml"]
        .iter()
        .filter(|f| crate::paths::config_dir().join(f).exists())
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Installed: {}, this copy is the installed one: {}\n\
         Starts instead of Explorer at sign-in: {}, another shell is set: {}\n\
         Explorer is running: {}\n\
         Windows taskbar hidden by Beckon: {}, last exit was clean: {}\n\
         Recent crashes counted: {}, sign-ins that did not get ready: {}\n\
         Crash memory files on this PC (never part of a report): {dumps}\n\
         Has: {files}\n",
        yes(crate::install::is_installed()),
        yes(crate::install::running_installed()),
        yes(crate::install::shell_at_sign_in()),
        yes(package.is_some_and(|p| {
            let p = p.to_lowercase();
            !p.is_empty() && !p.contains("beckon") && !p.contains("explorer")
        })),
        yes(!crate::shell::pids_named("explorer.exe").is_empty()),
        yes(state.taskbar_hidden),
        state.last_exit_clean(running).map_or("unknown", yes),
        state.crashes.len(),
        state.shell_unready_starts,
    )
}

/// What only the running Beckon knows.
fn inside() -> String {
    let (shown, hidden) = crate::tray::icons();
    format!(
        "Runs as the shell: {}\n\
         Mouse hook: {} ({} calls), keyboard hook: {} ({} calls)\n\
         Tray: {}, {} icons on the bar, {} hidden\n\
         Notifications: {:?}, listening for changes: {}\n\
         Do not disturb: {:?}\n\
         Apps quieted for a game: {}\n",
        yes(crate::shell::active()),
        yes(crate::mouse::hook_live()),
        crate::mouse::hook_calls(),
        yes(crate::winkey::hook_live()),
        crate::winkey::hook_calls(),
        yes(crate::tray::is_running()),
        shown.len(),
        hidden.len(),
        crate::notify::access(),
        yes(crate::notify::events_live()),
        crate::toggles::dnd(),
        crate::quiet::quieted_count(),
    )
}

fn settings() -> String {
    let path = crate::paths::config_file();
    let Ok(text) = std::fs::read_to_string(path) else {
        return "config.toml could not be read\n".into();
    };
    match toml::from_str::<crate::config::Config>(&text) {
        Ok(cfg) => settings_of(&cfg),
        Err(e) => {
            // Its message shows the line, which can hold anything.
            let line = e
                .span()
                .and_then(|s| text.get(..s.start))
                .map_or(0, |before| before.matches('\n').count() + 1);
            format!("config.toml has an error in line {line}\n")
        }
    }
}

fn settings_of(cfg: &crate::config::Config) -> String {
    let table = |c: &crate::config::Config| toml::Table::try_from(c).unwrap_or_default();
    let mut out = String::new();
    different(
        "",
        &table(cfg),
        &table(&crate::config::Config::default()),
        &mut out,
    );
    match out.is_empty() {
        true => "none\n".into(),
        false => out,
    }
}

/// Lists what `now` has other than `default`. Text and names the user made up
/// only count.
fn different(prefix: &str, now: &toml::Table, default: &toml::Table, out: &mut String) {
    use toml::Value;
    // Text here is always one of Beckon's own words, a key or a color.
    const WORDS_IN: [&str; 6] = [
        "hotkeys.",
        "mouse.",
        "theme.",
        "dnd.",
        "windows_shortcuts.",
        "bar.",
    ];
    // Lists of Beckon's own words.
    const LISTS: [&str; 5] = [
        "start.sections",
        "menu.sections",
        "menu.quick_tiles",
        "footer.items",
        "footer.popup",
    ];
    // Tables by monitor number.
    const BY_MONITOR: [&str; 2] = ["bar.monitors", "bar.layouts"];
    for (key, value) in now {
        let name = format!("{prefix}{key}");
        let usual = default.get(key);
        if usual == Some(value) {
            continue;
        }
        let shown = match (value, usual) {
            (Value::Table(t), _) => {
                let monitor = BY_MONITOR.iter().any(|b| name.starts_with(b));
                match usual {
                    Some(Value::Table(u)) if !u.is_empty() => {
                        different(&format!("{name}."), t, u, out);
                        continue;
                    }
                    _ if monitor => {
                        different(&format!("{name}."), t, &toml::Table::new(), out);
                        continue;
                    }
                    _ => format!("{} entries", t.len()),
                }
            }
            (Value::Array(a), _) if LISTS.contains(&name.as_str()) => a
                .iter()
                .map(|v| match v.as_str() {
                    Some(s) if s.chars().all(|c| c.is_ascii_lowercase() || c == '_') => s,
                    _ => "?",
                })
                .collect::<Vec<_>>()
                .join(", "),
            (Value::Array(a), _) => format!("{} entries", a.len()),
            (Value::String(s), usual) => {
                let own = WORDS_IN.iter().any(|w| name.starts_with(w))
                    || usual.is_some_and(|u| u.as_str().is_some_and(|u| !u.is_empty()));
                match own {
                    true => format!("{s:?}"),
                    false => "set".into(),
                }
            }
            (v, _) => v.to_string(),
        };
        let _ = writeln!(out, "{name} = {shown}");
    }
}

fn size(r: RECT) -> String {
    format!(
        "{}x{} at {},{}",
        r.right - r.left,
        r.bottom - r.top,
        r.left,
        r.top
    )
}

/// Every monitor with its windows from front to back, as the full-screen
/// check sees them.
fn screens(c: &mut Cleaner) -> String {
    struct Found {
        list: Vec<HWND>,
        minimized: usize,
        cloaked: usize,
    }
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
        let f = &mut *(data.0 as *mut Found);
        if IsWindowVisible(hwnd).as_bool() {
            if IsIconic(hwnd).as_bool() {
                f.minimized += 1;
            } else if crate::winlist::is_cloaked(hwnd) {
                f.cloaked += 1;
            } else {
                f.list.push(hwnd);
            }
        }
        true.into()
    }
    let mut found = Found {
        list: Vec::new(),
        minimized: 0,
        cloaked: 0,
    };
    let front = unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut _ as isize));
        GetForegroundWindow()
    };
    let mut s = String::new();
    let monitors = crate::monitors::all();
    for m in &monitors {
        let _ = writeln!(
            s,
            "Monitor {}: {}, {}% scale, free area {}, shows a full-screen app: {}",
            m.number,
            size(m.rect),
            m.dpi * 100 / 96,
            size(m.work),
            yes(crate::gamemode::covered(m.handle))
        );
        let here = |h: &&HWND| unsafe { on(**h) } == m.handle;
        let all: Vec<&HWND> = found.list.iter().filter(here).collect();
        for h in all.iter().take(WINDOWS_PER_MONITOR) {
            let _ = writeln!(s, "  {}", window(**h, m.handle, front, c));
        }
        if all.len() > WINDOWS_PER_MONITOR {
            let _ = writeln!(s, "  and {} more", all.len() - WINDOWS_PER_MONITOR);
        }
    }
    let _ = writeln!(
        s,
        "Not listed: {} minimized, {} on other desktops or hidden by Windows",
        found.minimized, found.cloaked
    );
    let listed = found.list.contains(&front);
    if !listed {
        let _ = writeln!(s, "The focus is on none of these windows");
    }
    s
}

unsafe fn on(h: HWND) -> HMONITOR {
    MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST)
}

fn window(h: HWND, monitor: HMONITOR, front: HWND, c: &mut Cleaner) -> String {
    let (mut pid, mut r) = (0u32, RECT::default());
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
        let _ = GetWindowRect(h, &mut r);
    }
    let exe = util::exe_of_pid(pid).unwrap_or_default();
    let mut s = c.program(&exe);
    let class = util::class_name(h);
    // Many apps are known by their class; Beckon's and Windows' stay.
    let own = class.starts_with("Beckon") || class.starts_with("Shell_");
    if own || crate::gamemode::desktop_class(&class) || !c.hides_apps() {
        // Some apps put paths or the user's name in theirs.
        let _ = write!(s, " [{}]", c.text(&class));
    }
    let _ = write!(s, " {}", size(r));
    if h == front {
        s.push_str(", FOCUS");
    }
    for word in crate::gamemode::explain(h, monitor) {
        let _ = write!(s, ", {word}");
    }
    s
}

fn trail(c: &mut Cleaner) -> String {
    crate::trail::entries()
        .iter()
        .map(|(at, text, more)| format!("{at} {}{more}\n", c.entry(text)))
        .collect()
}

// ---------- Logs ----------

/// The last lines of a file, however big it is.
fn tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let from = f.metadata()?.len().saturating_sub(LOG_TAIL);
        f.seek(SeekFrom::Start(from))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        Ok(buf)
    };
    String::from_utf8_lossy(&read().unwrap_or_default()).into_owned()
}

/// The newest two daily files of one kind of log, older first.
fn log_files(names: &[String], prefix: &str) -> Vec<String> {
    let mut mine: Vec<String> = names
        .iter()
        .filter(|n| {
            n.strip_prefix(prefix)
                .is_some_and(|r| r.starts_with('.') && r.ends_with(".log"))
        })
        .cloned()
        .collect();
    // The date is in the name.
    mine.sort();
    mine.split_off(mine.len().saturating_sub(2))
}

fn logs(c: &mut Cleaner) -> String {
    let dir = crate::paths::log_dir();
    let names: Vec<String> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let mut s = String::new();
    for (prefix, most) in [
        ("beckon", LOG_LINES),
        ("guard", HELPER_LINES),
        ("desktop", HELPER_LINES),
        ("install", HELPER_LINES),
        ("cli", HELPER_LINES),
    ] {
        let text: String = log_files(&names, prefix)
            .iter()
            .map(|f| tail(&dir.join(f)))
            .collect();
        // From the end, so that only lines that are shown are cleaned.
        let mut lines: Vec<String> = text
            .lines()
            .rev()
            .filter_map(|l| c.log_line(l))
            .take(most)
            .collect();
        if !lines.is_empty() {
            lines.reverse();
            let _ = writeln!(s, "[{prefix}]\n{}", lines.join("\n"));
        }
    }
    s
}

fn crashes(c: &mut Cleaner) -> String {
    let text = tail(&crate::paths::log_dir().join("crashes.log"));
    crash_lines(&text, c)
}

/// The newest crashes. An entry is a line with the time, the panic's message
/// (which may have several lines) and its stack.
fn crash_lines(text: &str, c: &mut Cleaner) -> String {
    const KEEP: usize = 10;
    let mut entries: Vec<Vec<&str>> = Vec::new();
    for line in text.lines() {
        let new = line.len() > 20 && line.as_bytes()[19] == b'Z' && line.contains(" pid=");
        if new {
            entries.push(Vec::new());
        }
        // Lines before the first entry are the rest of a cut one.
        if let Some(e) = entries.last_mut() {
            e.push(line);
        }
    }
    let mut s = String::new();
    for e in entries.iter().skip(entries.len().saturating_sub(KEEP)) {
        let head = e
            .iter()
            .position(|l| l.starts_with("  dump="))
            .unwrap_or(e.len());
        // As one text: what is quoted can go over several lines.
        let message = c.text(&e[..head].join(" "));
        let _ = writeln!(s, "{message}");
        for l in &e[head..] {
            let _ = writeln!(s, "{}", c.text(l));
        }
    }
    s
}

// ---------- `beckon --report` ----------

/// Where the running Beckon leaves the report it was asked for.
fn handed_over() -> PathBuf {
    crate::paths::data_dir().join("report.txt")
}

/// WM_BECKON_REPORT: another process asked for a report and waits until
/// `lparam`, on the clock of `util::now_ms`.
pub fn on_request(wparam: WPARAM, lparam: LPARAM) {
    let o = Options {
        note: String::new(),
        hide_apps: wparam.0 & HIDE_APPS != 0,
    };
    hand_over(&handed_over(), lparam.0 as u64, || build(&o));
}

/// Writes the report to `file`, but leaves nothing there once nobody waits for
/// it any more: a frozen Beckon gets to its messages much later.
fn hand_over(file: &Path, until: u64, report: impl FnOnce() -> String) {
    if util::now_ms() >= until {
        return;
    }
    if let Err(e) = util::write_atomic(file, report()) {
        tracing::error!("could not write the report: {e}");
    }
    if util::now_ms() >= until {
        let _ = std::fs::remove_file(file);
    }
}

/// The running Beckon's own report, or one from outside when there is none or
/// it doesn't answer.
pub fn from_outside(hide_apps: bool) -> String {
    let o = Options {
        note: String::new(),
        hide_apps,
    };
    let Some(main) = crate::app::find_running() else {
        return write_report(&o, Side::NotRunning);
    };
    let file = handed_over();
    let _ = std::fs::remove_file(&file);
    // Posted, not sent: a sent message can come in the middle of other work.
    let flags = WPARAM(if hide_apps { HIDE_APPS } else { 0 });
    let until = util::now_ms() + ANSWER_WITHIN.as_millis() as u64;
    let asked = unsafe {
        PostMessageW(
            Some(main),
            crate::app::WM_BECKON_REPORT,
            flags,
            LPARAM(until as isize),
        )
    };
    while asked.is_ok() && util::now_ms() < until {
        // It appears whole, or not at all.
        if let Ok(text) = std::fs::read_to_string(&file) {
            let _ = std::fs::remove_file(&file);
            return text;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // One that came just before the end.
    let _ = std::fs::remove_file(&file);
    write_report(&o, Side::Silent)
}

/// `beckon --report [file] [--hide-apps]`. Without a file it goes to the user's
/// folder, and says so.
pub fn command(file: Option<String>, hide_apps: bool) -> bool {
    let quiet = file.is_some();
    let path = file.map_or_else(
        || {
            std::env::var_os("USERPROFILE")
                .map_or_else(std::env::temp_dir, PathBuf::from)
                .join("beckon-report.txt")
        },
        PathBuf::from,
    );
    let saved = save(&path, &from_outside(hide_apps));
    if !quiet {
        crate::install::show_message(&match &saved {
            Ok(()) => format!(
                "The report is in {}\n\nRead it before you send it to anyone. Beckon doesn't send it.",
                path.display()
            ),
            Err(e) => e.clone(),
        });
    }
    saved.is_ok()
}

/// Saves a report with the line ends and the mark every Windows editor knows.
pub fn save(path: &Path, report: &str) -> Result<(), String> {
    let text = format!("\u{feff}{}", report.replace('\n', "\r\n"));
    std::fs::write(path, text).map_err(|e| format!("The report could not be saved: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_show_choices_but_no_personal_text() {
        let cfg: crate::config::Config = toml::from_str(
            r##"
            [bar]
            mode = "docked"
            auto_hide = false
            [bar.layouts.2]
            edge = "top"
            [clock]
            weather_city = "Springfield"
            [desktop.pictures]
            'Dell of Yae' = 'C:\private.png'
            [general]
            quiet_apps = ["secret.exe"]
            [startup.apps]
            "secret.exe" = "tray"
            [menu]
            sections = ["windows", "My Words"]
            [hotkeys]
            notes = "Ctrl+F9"
            [mouse]
            menu_click = "wheel"
            "##,
        )
        .unwrap();
        let s = settings_of(&cfg);
        for line in [
            "bar.mode = \"docked\"",
            "bar.auto_hide = false",
            "bar.layouts.2.edge = \"top\"",
            "clock.weather_city = set",
            "desktop.pictures = 1 entries",
            "general.quiet_apps = 1 entries",
            "startup.apps = 1 entries",
            "menu.sections = windows, ?",
            "hotkeys.notes = \"Ctrl+F9\"",
            "mouse.menu_click = \"wheel\"",
        ] {
            assert!(s.lines().any(|l| l == line), "{line} is missing in:\n{s}");
        }
        for private in ["Springfield", "Dell", "private", "secret", "Words"] {
            assert!(!s.contains(private), "{private} is in:\n{s}");
        }
        assert_eq!(settings_of(&Default::default()), "none\n");
    }

    #[test]
    fn crashes_keep_the_message_and_stack() {
        let text = "\n  rest of an old one\n\
            2026-12-26T10:00:00Z pid=4 version=0.1.0 panic thread=ui: panicked at src\\find.rs:12:5:\n\
            it is inside 'x' (bytes 1..2) of `my private\n\
            words`\n  dump=C:\\Users\\x\\beckon-1.dmp\n  stack:\n    beckon.exe+0x1a2b\n";
        let mut c = Cleaner::new(false);
        let s = crash_lines(text, &mut c);
        assert!(
            !s.contains("rest of") && !s.contains("private") && !s.contains("words"),
            "{s}"
        );
        assert!(
            s.contains("panicked at src\\find.rs:12:5: it is inside"),
            "{s}"
        );
        assert!(
            s.ends_with("  dump=beckon-1.dmp\n  stack:\n    beckon.exe+0x1a2b\n"),
            "{s}"
        );
    }

    #[test]
    fn picks_the_newest_logs_of_a_kind() {
        let names: Vec<String> = [
            "beckon.2026-12-27.log",
            "beckon.2026-12-25.log",
            "guard.2026-12-27.log",
            "beckon.2026-12-26.log",
            "crashes.log",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            log_files(&names, "beckon"),
            ["beckon.2026-12-26.log", "beckon.2026-12-27.log"]
        );
    }

    #[test]
    fn a_late_answer_leaves_no_file() {
        let file = std::env::temp_dir().join("beckon-late-answer.txt");
        let _ = std::fs::remove_file(&file);
        let now = util::now_ms();
        hand_over(&file, now + 60_000, || "in time".into());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "in time");
        std::fs::remove_file(&file).unwrap();
        hand_over(&file, now, || panic!("nobody waits for this one"));
        assert!(!file.exists());
        // The time ran out while the report was made.
        hand_over(&file, util::now_ms() + 50, || {
            std::thread::sleep(Duration::from_millis(100));
            "late".into()
        });
        assert!(!file.exists());
    }

    /// The whole report, from outside a running Beckon.
    #[test]
    fn a_report_has_its_parts() {
        let s = write_report(
            &Options {
                note: "the bar stays".into(),
                hide_apps: true,
            },
            Side::NotRunning,
        );
        for part in [
            "== What went wrong ==\nthe bar stays",
            "== PC ==",
            "== Setup ==",
            "== Screens and windows ==",
        ] {
            assert!(s.contains(part), "{part} is missing in:\n{s}");
        }
        assert!(!s.contains("== Counters =="));
    }

    /// The report of a running Beckon has what only it knows. Not under Wine,
    /// which can't tell whether Do not disturb is on.
    #[test]
    #[ignore]
    fn the_running_beckon_adds_its_own_state() {
        crate::trail::note("focus app=game.exe looks=maximized, FULL SCREEN");
        crate::trail::note("asked for Menu(Full)");
        let s = build(&Options::default());
        for part in [
            "== Beckon now ==",
            "== Overlays ==",
            " focus app=game.exe looks=maximized, FULL SCREEN\n",
            " asked for Menu(Full)\n",
            "Mouse hook: no",
            "== Counters ==",
        ] {
            assert!(s.contains(part), "{part} is missing in:\n{s}");
        }
    }

    /// Prints what a report makes of every line of real logs: put them in the
    /// log folder and run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn show_cleaned_logs() {
        let mut c = Cleaner::new(false);
        println!("{}", crashes(&mut c));
        for f in std::fs::read_dir(crate::paths::log_dir())
            .unwrap()
            .flatten()
        {
            let text = std::fs::read(f.path()).unwrap();
            for line in String::from_utf8_lossy(&text).lines() {
                if let Some(l) = c.log_line(line) {
                    println!("{l}");
                }
            }
        }
    }
}
