//! Startup app windows: keeps the desktop clean after sign-in.
//!
//! For the first five minutes after Windows starts Beckon as the shell,
//! Beckon notes which apps put a window on screen, and does what the Startup
//! apps page in Settings says with the first main window of each app: leave
//! it, minimize it, or close it (apps with a tray icon keep running there).
//! Each app is handled once. An app you open yourself in that time, from
//! Beckon or its tray icon, is left alone.
//!
//! It goes by the window's program, so it also covers apps Beckon doesn't
//! start itself (scheduled tasks, services). The choices are in config.toml
//! under `[startup.apps]`; what happened at the last sign-in is kept in
//! `%LOCALAPPDATA%\Beckon\startup_windows.toml`.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING, PWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    AssocQueryStringW, ASSOCF, ASSOCF_IS_PROTOCOL, ASSOCF_NONE, ASSOCSTR_EXECUTABLE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::quiet::key;

/// How long after sign-in windows count as "opened at sign-in".
const WATCH: Duration = Duration::from_secs(5 * 60);
/// A window gets this long to finish opening before it is minimized or closed.
const SETTLE_MS: u32 = 300;
/// When to look at how that went.
const VERIFY: Duration = Duration::from_secs(5);
const VERIFY_TICK_MS: u32 = 1000;
/// How long a program started from the Run box may take to show its window.
const RUN_BOX: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    Normal,
    Minimized,
    Tray,
}

impl Rule {
    pub const OPTIONS: [(&'static str, &'static str); 3] = [
        ("normal", "Normal"),
        ("minimized", "Minimized"),
        ("tray", "Close to tray"),
    ];

    fn from_name(s: &str) -> Rule {
        match s.trim().to_lowercase().as_str() {
            "minimized" => Rule::Minimized,
            "tray" => Rule::Tray,
            _ => Rule::Normal,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Rule::Normal => "normal",
            Rule::Minimized => "minimized",
            Rule::Tray => "tray",
        }
    }
}

/// Apps that open their window at sign-in although they work in the background,
/// and what happens to it unless Settings says otherwise.
///
/// Close to tray is only for apps that always keep running then. Discord quits
/// when its own "Minimize to tray" setting is off, so it is minimized. So is
/// Borderless Gaming: closing it may quit it too, and it often runs as admin
/// from a scheduled task, where Beckon can't start it hidden.
///
/// Wave Link only stays hidden when Windows tells it that it was started as a
/// startup task. Only Explorer can do that (there is no documented call), so
/// started by Beckon it always opens its window.
const DEFAULTS: &[(&str, Rule)] = &[
    ("borderlessgaming.exe", Rule::Minimized),
    ("discord.exe", Rule::Minimized),
    ("elgato.wavelink.exe", Rule::Tray),
];

/// What to do with the first window of `exe` (a path or file name).
pub fn rule_for(rules: &BTreeMap<String, String>, exe: &str) -> Rule {
    let k = key(exe);
    match rules.iter().find(|(a, _)| key(a) == k) {
        Some((_, v)) => Rule::from_name(v),
        None => DEFAULTS
            .iter()
            .find(|(a, _)| *a == k)
            .map_or(Rule::Normal, |(_, r)| *r),
    }
}

/// What became of an app's window at the last sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Left on screen.
    Shown,
    Minimized,
    /// Closed; the app is still running.
    Tray,
    /// Closed, and the app quit with it.
    Quit,
    /// Beckon asked it to close or minimize, but the window is still there.
    Stayed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    /// Program file name, lower case.
    pub exe: String,
    /// Seconds after sign-in.
    pub after: u64,
    pub outcome: Outcome,
}

impl Seen {
    /// "Opened a window 13 s after the last sign-in".
    pub fn describe(&self) -> String {
        let t = self.after;
        match self.outcome {
            Outcome::Shown => format!("Opened a window {t} s after the last sign-in"),
            Outcome::Minimized => format!("Minimized {t} s after the last sign-in"),
            Outcome::Tray => format!("Window closed {t} s after the last sign-in; still running"),
            Outcome::Quit => {
                "Quit when its window was closed at the last sign-in. Choose Minimized instead"
                    .into()
            }
            Outcome::Stayed => {
                "Its window stayed open at the last sign-in although Beckon asked it to go".into()
            }
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    window: Vec<Seen>,
}

fn file() -> std::path::PathBuf {
    crate::paths::data_dir().join("startup_windows.toml")
}

fn save(seen: &[Seen]) {
    let record = Record {
        window: seen.to_vec(),
    };
    crate::util::save_toml(
        &file(),
        "# Which apps opened a window at the last sign-in. Written by Beckon.\n\n",
        &record,
    );
}

/// The apps that opened a window at the last sign-in, in order.
pub fn last_sign_in() -> Vec<Seen> {
    std::fs::read_to_string(file())
        .ok()
        .and_then(|t| toml::from_str::<Record>(&t).ok())
        .map(|r| r.window)
        .unwrap_or_default()
}

/// A window waiting to be minimized or closed, or to be looked at afterwards.
struct Job {
    hwnd: isize,
    exe: String,
    rule: Rule,
    /// When Beckon acted on it.
    acted: Option<Instant>,
}

struct Watch {
    since: Instant,
    seen: Vec<Seen>,
    /// Apps that had their turn, or that the user opened.
    done: Vec<String>,
    jobs: Vec<Job>,
    /// What the user started through Beckon, squeezed (see `squeeze`).
    launched: Vec<String>,
    /// Until then every new window is taken to be the user's.
    hands_off: Option<Instant>,
}

/// Behind a lock because launches are reported from the launcher thread too.
/// Never held while calling into another app's window.
static WATCHING: Mutex<Option<Watch>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Watch) -> R) -> Option<R> {
    WATCHING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(f)
}

/// Starts the five minutes. Called once per sign-in, before the startup apps run.
pub fn start() {
    *WATCHING.lock().unwrap_or_else(|e| e.into_inner()) = Some(Watch {
        since: Instant::now(),
        seen: Vec::new(),
        done: Vec::new(),
        jobs: Vec::new(),
        launched: Vec::new(),
        hands_off: None,
    });
    save(&[]);
    check();
}

/// Lower-case letters and digits only, so "Elgato.WaveLink_g54w!App" and
/// "Wave Link.lnk" can be compared with a program's name.
fn squeeze(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether a launch target (path, shortcut, AppsFolder id), already squeezed,
/// looks like the program `exe`.
fn launches(target: &str, exe: &str) -> bool {
    let k = key(exe);
    let stem = squeeze(k.strip_suffix(".exe").unwrap_or(&k));
    // Very short names would be found inside anything.
    stem.len() >= 3 && target.contains(&stem)
}

/// The user started something through Beckon: its window is wanted. Call it
/// before handing the launch to the launcher thread.
pub fn user_launched(target: &str, args: &str) {
    if with(|w| w.launched.push(squeeze(&format!("{target} {args}")))).is_none() {
        return; // not just after sign-in
    }
    // A document, link or shortcut doesn't name its program. Finding that
    // reads files, so it runs on the launcher, just before the launch itself.
    let (target, args) = (target.to_string(), args.to_string());
    crate::apps::on_launcher(move || {
        if let Some(exe) = program_of(&target, &args, 0) {
            user_opened(&exe);
        }
    });
}

/// The Run box was closed. It doesn't tell what it started, if anything, so
/// new windows are left alone for a moment.
pub fn run_box_closed() {
    with(|w| w.hands_off = Some(Instant::now() + RUN_BOX));
}

/// What decides which program opens a launch target.
#[derive(Debug, PartialEq)]
enum Opens {
    /// The target is a program (its file name).
    Program(String),
    /// A shortcut file: whatever that starts.
    Shortcut,
    /// The program registered for this extension or kind.
    With(String),
    /// The user's default program for this address scheme.
    Scheme(String),
    /// An item of the shell's own (AppsFolder ids are matched by name).
    Unknown,
}

fn opens(target: &str, args: &str) -> Opens {
    let target = target.trim().trim_matches('"');
    if let Some((scheme, _)) = target.split_once(':') {
        // One letter is a drive.
        if scheme.len() > 1 && !scheme.contains(['\\', '/']) {
            return if scheme.eq_ignore_ascii_case("shell") {
                Opens::Unknown
            } else {
                Opens::Scheme(scheme.to_lowercase())
            };
        }
    }
    let file = target.rsplit(['\\', '/']).next().unwrap_or_default();
    match file.rsplit_once('.') {
        Some((_, e)) if e.eq_ignore_ascii_case("exe") => {
            match crate::startup::exe_of_launch(target, args) {
                Some(exe) => Opens::Program(exe),
                None => Opens::Unknown,
            }
        }
        Some((_, e)) if e.eq_ignore_ascii_case("lnk") => Opens::Shortcut,
        Some((_, e)) if !e.is_empty() => Opens::With(format!(".{}", e.to_lowercase())),
        _ => Opens::With("Directory".into()),
    }
}

/// The program that a launch of `target` ends up in. Needs COM, and may wait
/// for a disk.
fn program_of(target: &str, args: &str, depth: u32) -> Option<String> {
    match opens(target, args) {
        Opens::Program(exe) => Some(exe),
        Opens::Shortcut if depth < 3 => {
            let e = crate::jumplist::shortcut(std::path::Path::new(target))?;
            program_of(&e.target, &e.args, depth + 1)
        }
        Opens::With(kind) => handler_of(&kind, ASSOCF_NONE),
        // Without the flag Windows looks the scheme up as a file type, which
        // passes over the default browser the user chose.
        Opens::Scheme(scheme) => handler_of(&scheme, ASSOCF_IS_PROTOCOL),
        _ => None,
    }
}

/// The program registered to open an extension (".docx") or scheme ("https").
fn handler_of(kind: &str, flags: ASSOCF) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe {
        AssocQueryStringW(
            flags,
            ASSOCSTR_EXECUTABLE,
            &HSTRING::from(kind),
            w!("open"),
            Some(PWSTR(buf.as_mut_ptr())),
            &mut len,
        )
    }
    .ok()
    .ok()?;
    let end = buf.iter().position(|c| *c == 0)?;
    let path = String::from_utf16_lossy(&buf[..end]);
    let exe = path.rsplit(['\\', '/']).next()?;
    (!exe.is_empty()).then(|| exe.to_string())
}

/// The user opened `exe` (its tray icon, or something it opens): a window it
/// shows now is wanted.
pub fn user_opened(exe: &str) {
    let k = key(exe);
    with(|w| {
        w.jobs.retain(|j| j.acted.is_some() || j.exe != k);
        if !w.done.contains(&k) {
            w.done.push(k);
        }
    });
}

/// True for an app's main window, not a splash screen, updater or small
/// prompt: closing Discord's updater, say, would stop Discord from starting.
fn is_main_window(hwnd: HWND) -> bool {
    let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32);
    if style.contains(WS_THICKFRAME) || style.contains(WS_MAXIMIZEBOX) {
        return true;
    }
    // Fixed-size windows count when they are too big for a splash screen.
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if !style.contains(WS_CAPTION) || unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_err() {
        return false;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    big_enough(&wp.rcNormalPosition, dpi)
}

fn big_enough(r: &RECT, dpi: i32) -> bool {
    (r.right - r.left) * 96 / dpi >= 480 && (r.bottom - r.top) * 96 / dpi >= 360
}

/// Called after every refresh of the window list. Costs nothing once the five
/// minutes are over.
pub fn check() {
    let Some(over) = with(|w| w.since.elapsed() > WATCH) else {
        return;
    };
    if over {
        with(|w| w.launched.clear());
        // The last jobs still get finished; on_timer ends the watch then.
        if with(|w| w.jobs.is_empty()) == Some(true) {
            finish();
        }
        return;
    }
    let mut rules = None;
    let mut settle = false;
    let mut changed = false;
    for win in crate::winlist::windows() {
        let exe = key(&win.exe);
        // Store apps' frame host stands for many apps at once.
        if exe == "applicationframehost.exe" {
            continue;
        }
        if !crate::quiet::allowed(&exe) || with(|w| w.done.contains(&exe)) != Some(false) {
            continue;
        }
        if !is_main_window(win.hwnd) {
            continue;
        }
        if rules.is_none() {
            rules = crate::app::startup_window_rules();
        }
        let Some(rules) = rules.as_ref() else {
            return; // busy: the next refresh does it
        };
        let rule = rule_for(rules, &exe);
        with(|w| {
            w.done.push(exe.clone());
            if w.hands_off.is_some_and(|t| Instant::now() < t)
                || w.launched.iter().any(|t| launches(t, &exe))
            {
                tracing::info!(app = %exe, "startup window: opened by you, left alone");
                return;
            }
            let after = w.since.elapsed().as_secs();
            tracing::info!(app = %exe, after, minimized = win.minimized, ?rule, "startup window");
            let act = match rule {
                Rule::Normal => false,
                Rule::Minimized => !win.minimized,
                Rule::Tray => true,
            };
            if act {
                w.jobs.push(Job {
                    hwnd: win.hwnd.0 as isize,
                    exe,
                    rule,
                    acted: None,
                });
                settle = true;
            } else if !win.minimized {
                w.seen.push(Seen {
                    exe,
                    after,
                    outcome: Outcome::Shown,
                });
                changed = true;
            }
        });
    }
    if changed {
        save_seen();
    }
    if settle {
        start_timer(SETTLE_MS);
    }
}

fn save_seen() {
    if let Some(seen) = with(|w| w.seen.clone()) {
        save(&seen);
    }
}

fn finish() {
    *WATCHING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    tracing::info!("startup windows: done watching");
}

thread_local! {
    static TIMER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn start_timer(ms: u32) {
    stop_timer();
    let id = unsafe { SetTimer(None, 0, ms, Some(on_timer)) };
    TIMER.with(|t| t.set(id));
}

fn stop_timer() {
    let id = TIMER.with(|t| t.replace(0));
    if id != 0 {
        unsafe {
            let _ = KillTimer(None, id);
        }
    }
}

unsafe extern "system" fn on_timer(_: HWND, _: u32, _: usize, _: u32) {
    stop_timer();
    let Some(jobs) = with(|w| std::mem::take(&mut w.jobs)) else {
        return;
    };
    let mut left = Vec::new();
    let mut ended = Vec::new();
    for mut j in jobs {
        let hwnd = crate::util::isize_to_hwnd(j.hwnd);
        match j.acted {
            None => {
                tracing::info!(app = %j.exe, rule = j.rule.name(), "startup window: putting it away");
                match j.rule {
                    Rule::Tray => crate::winlist::close(hwnd),
                    _ => crate::winlist::minimize(hwnd),
                }
                j.acted = Some(Instant::now());
                left.push(j);
            }
            Some(t) if t.elapsed() < VERIFY => left.push(j),
            Some(_) => {
                let outcome = outcome(hwnd, &j);
                tracing::info!(app = %j.exe, ?outcome, "startup window: result");
                ended.push((j.exe, outcome));
            }
        }
    }
    let again = !left.is_empty();
    let changed = !ended.is_empty();
    with(|w| {
        let after = w.since.elapsed().as_secs();
        w.jobs.extend(left);
        for (exe, outcome) in ended {
            w.seen.push(Seen {
                exe,
                after: after.saturating_sub(VERIFY.as_secs()),
                outcome,
            });
        }
    });
    if changed {
        save_seen();
    }
    if again {
        start_timer(VERIFY_TICK_MS);
    }
}

fn outcome(hwnd: HWND, j: &Job) -> Outcome {
    let on_screen =
        unsafe { IsWindowVisible(hwnd).as_bool() } && !unsafe { IsIconic(hwnd).as_bool() };
    if on_screen {
        Outcome::Stayed
    } else if !crate::quiet::processes().iter().any(|(_, e)| *e == j.exe) {
        Outcome::Quit
    } else if j.rule == Rule::Tray {
        Outcome::Tray
    } else {
        Outcome::Minimized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_match_by_file_name_and_override_defaults() {
        let mut rules = BTreeMap::new();
        assert_eq!(rule_for(&rules, r"C:\x\Discord.exe"), Rule::Minimized);
        assert_eq!(rule_for(&rules, "BorderlessGaming.exe"), Rule::Minimized);
        assert_eq!(rule_for(&rules, "Elgato.WaveLink.exe"), Rule::Tray);
        assert_eq!(rule_for(&rules, "steam.exe"), Rule::Normal);
        rules.insert("Discord.exe".to_string(), "normal".to_string());
        rules.insert("steam.exe".to_string(), "Minimized".to_string());
        rules.insert("odd.exe".to_string(), "sideways".to_string());
        assert_eq!(rule_for(&rules, "discord.exe"), Rule::Normal);
        assert_eq!(rule_for(&rules, r"C:\Steam\STEAM.EXE"), Rule::Minimized);
        assert_eq!(rule_for(&rules, "odd.exe"), Rule::Normal);
    }

    #[test]
    fn own_launches_are_recognised() {
        let t = |s: &str| squeeze(s);
        assert!(launches(
            &t(r"shell:AppsFolder\Elgato.WaveLink_g54w8ztgkx496!App"),
            "Elgato.WaveLink.exe"
        ));
        assert!(launches(&t(r"C:\Start Menu\Discord.lnk"), "discord.exe"));
        assert!(!launches(&t(r"C:\Start Menu\Discord.lnk"), "steam.exe"));
        // Too short to tell.
        assert!(!launches(&t(r"C:\obsidian\obs.lnk"), "ob.exe"));
    }

    #[test]
    fn launches_lead_to_their_program() {
        let with = |s: &str| Opens::With(s.into());
        assert_eq!(opens(r"C:\Docs\report.DOCX", ""), with(".docx"));
        assert_eq!(
            opens("https://example.com/a.exe", ""),
            Opens::Scheme("https".into())
        );
        assert_eq!(opens(r"C:\Docs", ""), with("Directory"));
        assert_eq!(opens(r"C:\Menu\Wave Link.lnk", ""), Opens::Shortcut);
        assert_eq!(opens(r"shell:AppsFolder\A.B_c!App", ""), Opens::Unknown);
        let app = |s: &str| Opens::Program(s.into());
        assert_eq!(opens(r"C:\x\WINWORD.EXE", "/n"), app("WINWORD.EXE"));
        assert_eq!(
            opens(r"C:\x\Update.exe", "--processStart Slack.exe"),
            app("Slack.exe")
        );
    }

    #[test]
    fn splash_screens_are_not_main_windows() {
        let r = |w, h| RECT {
            left: 10,
            top: 10,
            right: 10 + w,
            bottom: 10 + h,
        };
        assert!(!big_enough(&r(300, 350), 96));
        assert!(!big_enough(&r(600, 700), 192));
        assert!(big_enough(&r(800, 600), 96));
    }

    #[test]
    fn record_round_trip() {
        let r = Record {
            window: vec![Seen {
                exe: "discord.exe".into(),
                after: 12,
                outcome: Outcome::Tray,
            }],
        };
        let text = toml::to_string_pretty(&r).unwrap();
        assert_eq!(toml::from_str::<Record>(&text).unwrap().window, r.window);
    }
}
