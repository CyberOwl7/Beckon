//! Which app a window or a pin belongs to, so the bar shows one entry per app.
//!
//! A window's app is its AppUserModelID (set by the app on the window or by
//! its package) or else its program path. A pin's app comes from the shell:
//! the AppUserModelID and target program of a `shell:AppsFolder` entry or a
//! shortcut, or the program itself. A pin matches a window when both have an
//! AppUserModelID and they agree, or otherwise when the program paths agree.
//!
//! Some programs are launchers: Steam's window belongs to `steamwebhelper.exe`,
//! which `steam.exe` starts from a subfolder of its own. A window without an
//! AppUserModelID therefore also records its launcher: the outermost process
//! in its parent chain whose folder holds the window's program. It matches a
//! pin of the launcher and groups with the launcher's own windows.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand, PKEY_Link_Arguments,
    PKEY_Link_TargetParsingPath,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{IShellItem2, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use crate::winlist::WindowInfo;

/// An app's identity: AppUserModelID and program path, both lowercase, either may be empty.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct AppId {
    pub aumid: String,
    pub exe: String,
    /// The program that started `exe` from its own folder (windows only; empty if none).
    pub launcher: String,
    /// The program in the window's relaunch command (windows only; empty if none).
    pub relaunch: String,
}

impl AppId {
    /// The grouping key for windows.
    fn key(&self) -> String {
        if !self.aumid.is_empty() {
            format!("id:{}", self.aumid)
        } else if !self.launcher.is_empty() {
            format!("exe:{}", self.launcher)
        } else {
            format!("exe:{}", self.exe)
        }
    }

    /// Whether the window `other` belongs to this pin's app: by ID when both
    /// have one, else by program. A window's program counts as its own, its
    /// launcher's, or the one its relaunch command names (Steam's window,
    /// "Valve.Steam.Client" in steamwebhelper.exe, relaunches steam.exe).
    pub fn matches(&self, other: &AppId) -> bool {
        if !self.aumid.is_empty() && !other.aumid.is_empty() && self.aumid == other.aumid {
            return true;
        }
        if self.exe.is_empty() {
            return false;
        }
        if !self.aumid.is_empty() && !other.aumid.is_empty() {
            // Different IDs: only a launcher or relaunch link joins them.
            return [&other.launcher, &other.relaunch]
                .iter()
                .any(|e| same_program(&self.exe, e));
        }
        [&other.exe, &other.launcher, &other.relaunch]
            .iter()
            .any(|e| same_program(&self.exe, e))
    }

    /// The app's name in the list of what is used (see `learn`), where search
    /// doesn't list it: what `apps::App::target` would be, or its program.
    pub fn target(&self) -> String {
        if !self.aumid.is_empty() {
            crate::pins::app_target(&self.aumid).to_lowercase()
        } else if !self.launcher.is_empty() {
            self.launcher.clone()
        } else {
            squirrel_stub(&self.exe).into_owned()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.aumid.is_empty() && self.exe.is_empty()
    }
}

/// Whether two lowercase program paths are the same app. Squirrel installs
/// (Discord, Firebot) run `<root>\\app-<version>\\app.exe` from a stub
/// `<root>\\app.exe`: both count as one.
fn same_program(a: &str, b: &str) -> bool {
    let file = |p: &str| p.rfind('\\').map_or(0, |i| i + 1);
    !a.is_empty()
        && !b.is_empty()
        && (a == b || a[file(a)..] == b[file(b)..] && squirrel_stub(a) == squirrel_stub(b))
}

/// `<root>\\app-1.2.3\\x.exe` -> `<root>\\x.exe`; other paths unchanged.
fn squirrel_stub(exe: &str) -> std::borrow::Cow<'_, str> {
    let parts: Vec<&str> = exe.split('\\').collect();
    if parts.len() >= 3 {
        let dir = parts[parts.len() - 2];
        if let Some(v) = dir.strip_prefix("app-") {
            if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') {
                let mut out: Vec<&str> = parts[..parts.len() - 2].to_vec();
                out.push(parts[parts.len() - 1]);
                return out.join("\\").into();
            }
        }
    }
    exe.into()
}

thread_local! {
    /// Window identities: (id, when the window was first seen, when read).
    static WINDOWS: RefCell<HashMap<isize, (AppId, Instant, Instant)>> = RefCell::new(HashMap::new());
    /// Pin identities, with when resolving failed (it is tried again later).
    static PINS: RefCell<HashMap<String, (AppId, Option<Instant>)>> = RefCell::new(HashMap::new());
}

/// Apps may set a window's ID a little after creating it: during this long
/// after a window is first seen, its identity is re-read every `YOUNG_TTL`.
/// After that it is read once more and then kept until the window closes or
/// its title changes (reading it means opening the process and the window's
/// property store, which used to happen on most bar paints).
const SETTLE: Duration = Duration::from_secs(10);
const YOUNG_TTL: Duration = Duration::from_secs(1);

fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

/// The command line a window's app gave to start it again ("" if none).
fn relaunch_command(hwnd: HWND) -> String {
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) else {
            return String::new();
        };
        let Ok(v) = store.GetValue(&PKEY_AppUserModel_RelaunchCommand) else {
            return String::new();
        };
        PropVariantToStringAlloc(&v).map_or_else(|_| String::new(), take_pwstr)
    }
}

/// The program and arguments of a relaunch command line, if it names an .exe
/// by full path.
fn relaunch_parts(cmd: &str) -> Option<(&str, &str)> {
    let (exe, args) = crate::util::split_command(cmd);
    let full = exe.to_ascii_lowercase().ends_with(".exe") && exe.contains(":\\");
    full.then_some((exe, args))
}

/// The program of a relaunch command line, lowercase ("" if `relaunch_parts`
/// has none).
fn relaunch_program(cmd: &str) -> String {
    relaunch_parts(cmd).map_or_else(String::new, |(exe, _)| exe.to_lowercase())
}

fn window_aumid(hwnd: HWND) -> String {
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            if let Ok(v) = store.GetValue(&PKEY_AppUserModel_ID) {
                if let Ok(p) = PropVariantToStringAlloc(&v) {
                    let s = take_pwstr(p);
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
        // Packaged apps: the process's own ID.
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let r = GetApplicationUserModelId(h, &mut len, Some(PWSTR(buf.as_mut_ptr())));
        let _ = CloseHandle(h);
        if r.is_ok() && len > 0 {
            let n = (len as usize).saturating_sub(1).min(buf.len());
            return String::from_utf16_lossy(&buf[..n]);
        }
        String::new()
    }
}

thread_local! {
    /// Launchers by process: (pid, exe) -> launcher, so a process's windows
    /// look up its parents once.
    static LAUNCHERS: RefCell<HashMap<(u32, String), String>> = RefCell::new(HashMap::new());
}

/// How many parents up a launcher is looked for.
const LAUNCHER_DEPTH: usize = 4;

/// The folder of a lowercase program path, with its trailing backslash.
fn folder_of(exe: &str) -> Option<&str> {
    exe.rfind('\\').map(|i| &exe[..=i])
}

/// The launcher of `exe` among its parents' programs (nearest first, all
/// lowercase): the outermost of the unbroken run of parents whose folder holds
/// `exe`. Programs in the Windows folder and on a drive's root don't count,
/// so `explorer.exe` and `cmd.exe` launch nothing here.
fn pick_launcher(exe: &str, parents: &[String], windir: &str) -> String {
    let mut found = String::new();
    for p in parents {
        let Some(dir) = folder_of(p) else { break };
        let system = !windir.is_empty() && crate::util::strip_prefix_ci(p, windir).is_some();
        let root = dir.matches('\\').count() < 2;
        if system || root || p == exe || !exe.starts_with(dir) {
            if p == exe {
                // Another copy of the same program (helpers start helpers).
                continue;
            }
            break;
        }
        found.clone_from(p);
    }
    found
}

fn process_times(pid: u32) -> Option<(u64, String)> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let times = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        let name = crate::util::process_image(h);
        let _ = CloseHandle(h);
        times.ok()?;
        let created = (c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64;
        Some((created, name?.to_lowercase()))
    }
}

/// Parent ids of every process, from one snapshot.
fn parent_ids() -> HashMap<u32, u32> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            map.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// The launcher of the program behind `hwnd` (see `pick_launcher`).
fn window_launcher(hwnd: HWND, exe: &str) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return String::new();
    }
    let key = (pid, exe.to_string());
    if let Some(l) = LAUNCHERS.with(|m| m.borrow().get(&key).cloned()) {
        return l;
    }
    let launcher = (|| {
        let (mut created, _) = process_times(pid)?;
        let parents_of = parent_ids();
        let mut chain = Vec::new();
        let mut cur = pid;
        for _ in 0..LAUNCHER_DEPTH {
            let Some(&parent) = parents_of.get(&cur) else {
                break;
            };
            if parent == 0 || parent == cur {
                break;
            }
            // A parent id can be reused after the parent exits: the real
            // parent started before its child.
            let Some((t, path)) = process_times(parent) else {
                break;
            };
            if t > created {
                break;
            }
            chain.push(path);
            created = t;
            cur = parent;
        }
        let windir = std::env::var("SystemRoot")
            .map(|w| format!("{}\\", w.trim_end_matches('\\').to_lowercase()))
            .unwrap_or_default();
        let launcher = pick_launcher(exe, &chain, &windir);
        tracing::info!(pid, exe, ?chain, launcher, "window program's parents");
        Some(launcher)
    })()
    .unwrap_or_else(|| {
        tracing::info!(pid, exe, "window program's parents not readable");
        String::new()
    });
    LAUNCHERS.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 256 {
            m.clear();
        }
        m.insert(key, launcher.clone());
    });
    launcher
}

/// The app a window belongs to.
pub fn of_window(hwnd: HWND) -> AppId {
    let key = hwnd.0 as isize;
    let now = Instant::now();
    let cached = WINDOWS.with(|w| {
        w.borrow().get(&key).map(|(id, first, read)| {
            let settled = read.duration_since(*first) >= SETTLE;
            let fresh = settled || read.elapsed() < YOUNG_TTL;
            (id.clone(), *first, fresh)
        })
    });
    let first = match cached {
        Some((id, _, true)) => return id,
        Some((_, first, false)) => first,
        None => now,
    };
    let aumid = window_aumid(hwnd).to_lowercase();
    let exe = crate::icons::exe_path(hwnd)
        .unwrap_or_default()
        .to_lowercase();
    // Even a window with its own ID (Steam's) may need its launcher to find its pin.
    let launcher = if exe.is_empty() {
        String::new()
    } else {
        window_launcher(hwnd, &exe)
    };
    let id = AppId {
        aumid,
        exe,
        launcher,
        relaunch: relaunch_program(&relaunch_command(hwnd)),
    };
    WINDOWS.with(|w| {
        let mut w = w.borrow_mut();
        if w.len() > 512 {
            w.clear();
        }
        w.insert(key, (id.clone(), first, now));
    });
    id
}

/// Reads a window's identity again next time (its title changed).
pub fn forget_window(hwnd: HWND) {
    WINDOWS.with(|w| {
        if let Ok(mut w) = w.try_borrow_mut() {
            if let Some(e) = w.get_mut(&(hwnd.0 as isize)) {
                // Re-read once; it stays settled if the window is old enough.
                e.2 = e.1;
            }
        }
    });
}

/// Reads a window's identity again now. True if it changed.
pub fn reread_window(hwnd: HWND) -> bool {
    let key = hwnd.0 as isize;
    let Some(before) = WINDOWS.with(|w| w.borrow().get(&key).map(|e| e.0.clone())) else {
        return false; // not read yet, so shown nowhere
    };
    forget_window(hwnd);
    of_window(hwnd) != before
}

/// Drops identities of windows that are gone.
pub fn retain_windows(alive: &[HWND]) {
    WINDOWS.with(|w| {
        if let Ok(mut w) = w.try_borrow_mut() {
            w.retain(|k, _| alive.iter().any(|h| h.0 as isize == *k));
        }
    });
}

/// The app a pin starts (empty for groups, folders, web links and documents).
pub fn of_pin(pin: &crate::pins::Pin) -> AppId {
    if pin.group || pin.target.is_empty() || crate::pins::is_url(&pin.target) {
        return AppId::default();
    }
    if let Some((id, failed)) = PINS.with(|p| p.borrow().get(&pin.target).cloned()) {
        if failed.is_none_or(|t| t.elapsed() < PIN_RETRY) {
            return id;
        }
    }
    let (id, ok) = match resolve_target(&pin.target) {
        Some(id) => (id, true),
        None => (AppId::default(), false),
    };
    tracing::info!(target = %pin.target, aumid = %id.aumid, exe = %id.exe, ok, "pin's app");
    let failed = (!ok).then(Instant::now);
    PINS.with(|p| {
        p.borrow_mut()
            .insert(pin.target.clone(), (id.clone(), failed))
    });
    id
}

/// How soon a pin the shell couldn't read (early in sign-in) is read again.
const PIN_RETRY: Duration = Duration::from_secs(20);

/// Splits a command line into arguments, keeping "quoted parts" together.
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The program file `target` names by itself, without asking the shell: a path,
/// or an unpackaged program in the apps folder (shell:AppsFolder\{known
/// folder}\path\app.exe). Lowercase.
pub fn target_exe(target: &str) -> Option<String> {
    let lower = target.to_lowercase();
    if let Some(app) = lower.strip_prefix("shell:appsfolder\\") {
        return implied_id_path(app);
    }
    (lower.ends_with(".exe") && !lower.starts_with("shell:")).then_some(lower)
}

/// A pin's app, or None if the shell couldn't read the pin's target.
fn resolve_target(target: &str) -> Option<AppId> {
    let lower = target.to_lowercase();
    if let Some(exe) = target_exe(&lower) {
        return Some(AppId {
            exe,
            ..Default::default()
        });
    }
    let link = unsafe {
        let item =
            SHCreateItemFromParsingName::<_, _, IShellItem2>(&HSTRING::from(target), None).ok()?;
        let text = |key| item.GetString(key).map(take_pwstr).unwrap_or_default();
        crate::startmenu::Link {
            target: text(&PKEY_Link_TargetParsingPath),
            args: text(&PKEY_Link_Arguments),
            aumid: text(&PKEY_AppUserModel_ID),
        }
    };
    Some(of_link(target, &link))
}

/// The app that `target`, an entry of the apps folder or a shortcut that says
/// `link`, starts.
pub fn of_link(target: &str, link: &crate::startmenu::Link) -> AppId {
    let lower = target.to_lowercase();
    let mut id = AppId {
        aumid: link.aumid.to_lowercase(),
        ..Default::default()
    };
    // A shortcut with arguments (explorer.exe C:\Projects, cmd /k ...) opens
    // something specific: it doesn't stand for every window of that program.
    // Plain --flags (browsers' --profile-directory=...) don't count.
    let args = split_args(&link.args);
    let program = link.target.to_lowercase();
    if args.iter().all(|a| a.starts_with("--")) && program.ends_with(".exe") {
        id.exe = program;
    }
    // Unpackaged programs listed in the apps folder without a shortcut carry
    // an implied ID, "{known folder}\path\app.exe". Their windows report
    // none, so the program path is what matches.
    if let Some(exe) = implied_id_path(&id.aumid) {
        id.aumid.clear();
        if id.exe.is_empty() {
            id.exe = exe;
        }
        return id;
    }
    // A shell:AppsFolder entry is named by its ID, or by its program's path.
    if id.aumid.is_empty() {
        if let Some(rest) = lower.strip_prefix("shell:appsfolder\\") {
            if !rest.ends_with(".exe") {
                id.aumid = rest.to_string();
            } else if id.exe.is_empty() && rest.contains(":\\") {
                id.exe = rest.to_string();
            }
        }
    }
    id
}

/// The program path of an implied app ID "{known folder GUID}\rel\app.exe", lowercase.
fn implied_id_path(id: &str) -> Option<String> {
    let (guid, rel) = split_implied_id(id)?;
    let guid = windows::core::GUID::try_from(guid).ok()?;
    let dir = unsafe {
        let p = windows::Win32::UI::Shell::SHGetKnownFolderPath(
            &guid,
            windows::Win32::UI::Shell::KF_FLAG_DEFAULT,
            None,
        )
        .ok()?;
        take_pwstr(p)
    };
    if dir.is_empty() {
        return None;
    }
    Some(format!("{}\\{}", dir.trim_end_matches('\\'), rel).to_lowercase())
}

/// Splits "{GUID}\rel\app.exe" into the GUID (without braces) and the relative path.
fn split_implied_id(id: &str) -> Option<(&str, &str)> {
    let rest = id.strip_prefix('{')?;
    let (guid, rel) = rest.split_once("}\\")?;
    (guid.len() == 36 && rel.to_lowercase().ends_with(".exe") && !rel.is_empty())
        .then_some((guid, rel))
}

/// One bar entry: an app's windows, the one to show first.
#[derive(Clone, Debug)]
pub struct Group {
    /// The window the entry stands for: the app's most recently used one.
    pub rep: WindowInfo,
    /// All its windows, most recently used first.
    pub members: Vec<isize>,
}

/// Bar entries for `windows` (already in bar order). Windows matching a pin
/// go to `pinned[pin index]` instead (searched in `all` for pins, so a pin shows
/// its app running on any monitor). With `group` off every window is its own
/// entry and pins don't take windows.
pub struct Grouping {
    pub tasks: Vec<Group>,
    pub pinned: Vec<Vec<isize>>,
}

pub fn build(
    windows: &[WindowInfo],
    all: &[WindowInfo],
    pins: &[crate::pins::Pin],
    group: bool,
) -> Grouping {
    let mru = crate::winlist::windows_mru();
    let rank = |h: isize| {
        mru.iter()
            .position(|w| w.hwnd.0 as isize == h)
            .unwrap_or(usize::MAX)
    };
    if !group {
        return Grouping {
            tasks: windows
                .iter()
                .map(|w| Group {
                    rep: w.clone(),
                    members: vec![w.hwnd.0 as isize],
                })
                .collect(),
            pinned: vec![Vec::new(); pins.len()],
        };
    }
    let pin_ids: Vec<AppId> = pins.iter().map(of_pin).collect();
    let mut pinned: Vec<Vec<isize>> = vec![Vec::new(); pins.len()];
    let mut taken: Vec<isize> = Vec::new();
    for w in all {
        let id = of_window(w.hwnd);
        if id.is_empty() {
            continue;
        }
        // A pin with the window's own ID first, then one of its program.
        let exact = (!id.aumid.is_empty())
            .then(|| pin_ids.iter().position(|p| p.aumid == id.aumid))
            .flatten();
        let found = exact.or_else(|| pin_ids.iter().position(|p| !p.is_empty() && p.matches(&id)));
        if let Some(i) = found {
            pinned[i].push(w.hwnd.0 as isize);
            taken.push(w.hwnd.0 as isize);
        }
    }
    for list in pinned.iter_mut() {
        list.sort_by_key(|h| rank(*h));
    }
    let mut tasks: Vec<Group> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for w in windows {
        let h = w.hwnd.0 as isize;
        if taken.contains(&h) {
            continue;
        }
        let id = of_window(w.hwnd);
        let key = if id.is_empty() {
            format!("hwnd:{h}")
        } else {
            id.key()
        };
        match keys.iter().position(|k| *k == key) {
            Some(i) => tasks[i].members.push(h),
            None => {
                keys.push(key);
                tasks.push(Group {
                    rep: w.clone(),
                    members: vec![h],
                });
            }
        }
    }
    for g in tasks.iter_mut() {
        g.members.sort_by_key(|h| rank(*h));
        if let Some(first) = g.members.first() {
            if let Some(w) = windows.iter().find(|w| w.hwnd.0 as isize == *first) {
                g.rep = w.clone();
            }
        }
    }
    Grouping { tasks, pinned }
}

/// A plain-text account of each bar pin's app and each open window's app,
/// and which pin each window goes to (`beckon --apps`).
pub fn explain() -> String {
    use std::fmt::Write;
    crate::winlist::refresh();
    let pins = crate::pins::Pins::load().bar;
    let all = crate::winlist::windows();
    let mut s = String::from("Pins:\n");
    for (i, p) in pins.iter().enumerate() {
        let id = of_pin(p);
        let _ = writeln!(
            s,
            "  [{i}] {} | target={} | aumid={} | exe={}",
            p.name, p.target, id.aumid, id.exe
        );
    }
    let g = build(&all, &all, &pins, true);
    s.push_str("\nWindows:\n");
    for w in &all {
        let h = w.hwnd.0 as isize;
        let id = of_window(w.hwnd);
        let pin = g
            .pinned
            .iter()
            .position(|m| m.contains(&h))
            .map_or_else(|| "own button".into(), |i| format!("pin [{i}]"));
        let _ = writeln!(
            s,
            "  {h:#x} {} | aumid={} | exe={} | launcher={} | relaunch={} -> {pin}",
            w.title, id.aumid, id.exe, id.launcher, id.relaunch
        );
    }
    s
}

/// Click on an entry with these windows (most recent first): with one window,
/// switch to it or minimize it if it's in front; with several, switch to the
/// most recent, or step to the next one if one of them is in front already.
pub fn click(members: &[isize]) {
    let active = crate::winlist::active().map(|h| h.0 as isize);
    let hwnd = crate::util::isize_to_hwnd;
    match members {
        [] => {}
        [one] => {
            let h = hwnd(*one);
            let iconic = unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(h).as_bool() };
            if active == Some(*one) && !iconic {
                crate::winlist::minimize(h);
            } else {
                crate::winlist::activate(h);
            }
        }
        many => {
            // Step in a fixed (handle) order so repeated clicks visit every window.
            let mut order: Vec<isize> = many.to_vec();
            order.sort();
            match active.and_then(|a| order.iter().position(|h| *h == a)) {
                Some(i) => crate::winlist::activate(hwnd(order[(i + 1) % order.len()])),
                None => crate::winlist::activate(hwnd(many[0])),
            }
        }
    }
}

/// Brings the app with this AppUserModelID to the front: its most recently
/// used window if it has one, else the app is started.
pub fn open_app(aumid: &str) {
    let pin = crate::pins::Pin {
        target: crate::pins::app_target(aumid),
        ..Default::default()
    };
    let mut id = of_pin(&pin);
    if id.aumid.is_empty() {
        id.aumid = aumid.to_lowercase();
    }
    let window = crate::winlist::windows_mru()
        .into_iter()
        .find(|w| id.matches(&of_window(w.hwnd)));
    match window {
        Some(w) => crate::winlist::activate(w.hwnd),
        None => crate::apps::open(&pin.target),
    }
}

/// What apps are called, by `AppId::key`. Read from disk once, on a thread of
/// its own.
struct Names {
    known: BTreeMap<String, String>,
    /// Windows of the apps still to be looked up.
    waiting: Vec<(String, isize)>,
    reading: bool,
}

static NAMES: Mutex<Names> = Mutex::new(Names {
    known: BTreeMap::new(),
    waiting: Vec::new(),
    reading: false,
});

/// What the app behind `hwnd` is called, as in the Start menu or its program's
/// version info. The first time that is the file name of its program `exe`
/// ("Firefox" for firefox.exe); `ready` is called on another thread when the
/// real name is there.
pub fn name_of(hwnd: HWND, exe: &str, ready: fn()) -> String {
    let key = of_window(hwnd).key();
    let plain = plain_name(exe);
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(name) = names.known.get(&key) {
        return name.clone();
    }
    names.known.insert(key.clone(), plain.clone());
    names.waiting.push((key, hwnd.0 as isize));
    if !names.reading {
        names.reading = std::thread::Builder::new()
            .name("app-names".into())
            .spawn(move || {
                read_names();
                ready();
            })
            .is_ok();
    }
    plain
}

fn read_names() {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    loop {
        let next = {
            let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
            let next = names.waiting.pop();
            names.reading = next.is_some();
            next
        };
        let Some((key, hwnd)) = next else { break };
        let hwnd = crate::util::isize_to_hwnd(hwnd);
        let name = listed_app(hwnd).map(|p| p.name).or_else(|| {
            let exe = crate::icons::exe_path(hwnd)?;
            Some(crate::pins::app_name(&exe))
        });
        if let Some(name) = name {
            let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
            names.known.insert(key, name);
        }
    }
    if com {
        unsafe { CoUninitialize() };
    }
}

/// "firefox.exe" as a name: "Firefox".
fn plain_name(exe: &str) -> String {
    let stem = match exe.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => exe,
    };
    let mut c = stem.chars();
    c.next()
        .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Whether two windows are the same app's.
pub fn same_app(a: HWND, b: HWND) -> bool {
    let (a, b) = (of_window(a), of_window(b));
    !a.is_empty() && a.key() == b.key()
}

/// The item for the app behind `hwnd` in the shell's list of apps, by the
/// window's ID. It stays the same when an update moves the program, and starts
/// what the program alone doesn't: a Store app, a browser's web app.
fn listed_app(hwnd: HWND) -> Option<crate::pins::Pin> {
    let id = window_aumid(hwnd);
    if id.is_empty() || id.contains('\\') {
        return None;
    }
    // Apps may give their windows an ID that the shell has no item for.
    let target = crate::pins::app_target(&id);
    Some(crate::pins::Pin {
        name: shell_name(&target)?,
        target,
        ..Default::default()
    })
}

/// The program to start for the app of a window with this program.
fn program_to_start(hwnd: HWND, exe: &str) -> String {
    // The next update removes the folder of this version; the stub stays.
    let stub = squirrel_stub(exe);
    if stub != exe {
        let there = std::path::Path::new(&*stub).is_file();
        return if there { stub.into() } else { exe.into() };
    }
    // Steam's helper can't start a window itself: its launcher can.
    let launcher = of_window(hwnd).launcher;
    if launcher.is_empty() {
        exe.into()
    } else {
        launcher
    }
}

/// A pin for the app behind `hwnd`.
pub fn pin_of(hwnd: HWND) -> Option<crate::pins::Pin> {
    if let Some(pin) = listed_app(hwnd) {
        return Some(pin);
    }
    let exe = crate::icons::exe_path(hwnd)?;
    let program = program_to_start(hwnd, &exe);
    let mut pin = crate::pins::for_path(&program);
    if program != exe {
        pin.name = crate::pins::app_name(&program);
    }
    Some(pin)
}

/// What the shell calls an item, or None if there is no such item.
fn shell_name(target: &str) -> Option<String> {
    unsafe {
        let item: IShellItem2 = SHCreateItemFromParsingName(&HSTRING::from(target), None).ok()?;
        let name = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        Some(take_pwstr(name)).filter(|n| !n.is_empty())
    }
}

/// Starts another window of the app behind `hwnd` (middle-click on its entry).
pub fn new_window(hwnd: HWND) {
    if let Some(app) = listed_app(hwnd) {
        return crate::apps::open(&app.target);
    }
    // The app's own command for this: a browser names the window's profile.
    if let Some((exe, args)) = relaunch_parts(&relaunch_command(hwnd)) {
        return crate::apps::run(exe, args);
    }
    if let Some(exe) = crate::icons::exe_path(hwnd) {
        crate::apps::open(&program_to_start(hwnd, &exe));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: &str = "c:\\windows\\";

    #[test]
    fn a_program_has_a_name_before_its_own_is_read() {
        assert_eq!(plain_name("firefox.exe"), "Firefox");
        assert_eq!(plain_name("My.App.EXE"), "My.App");
        assert_eq!(plain_name(""), "");
    }

    #[test]
    fn steam_helper_goes_to_steam() {
        let exe = "c:\\program files (x86)\\steam\\bin\\cef\\cef.win64\\steamwebhelper.exe";
        let parents = [
            exe.to_string(),
            "c:\\program files (x86)\\steam\\steam.exe".to_string(),
            "c:\\users\\yae\\appdata\\local\\beckon\\beckon.exe".to_string(),
        ];
        assert_eq!(
            pick_launcher(exe, &parents, WIN),
            "c:\\program files (x86)\\steam\\steam.exe"
        );
    }

    #[test]
    fn unrelated_parents_are_not_launchers() {
        let exe = "c:\\program files\\app\\app.exe";
        let shell = ["c:\\windows\\explorer.exe".to_string()];
        assert_eq!(pick_launcher(exe, &shell, WIN), "");
        let cmd = ["c:\\windows\\system32\\cmd.exe".to_string()];
        assert_eq!(
            pick_launcher("c:\\windows\\system32\\notepad.exe", &cmd, WIN),
            ""
        );
        let other = ["c:\\program files\\other\\other.exe".to_string()];
        assert_eq!(pick_launcher(exe, &other, WIN), "");
        let root = ["c:\\tool.exe".to_string()];
        assert_eq!(pick_launcher("c:\\games\\x.exe", &root, WIN), "");
    }

    #[test]
    fn launcher_run_stops_at_first_outsider() {
        let exe = "c:\\games\\steam\\bin\\helper.exe";
        let parents = [
            "c:\\program files\\other\\other.exe".to_string(),
            "c:\\games\\steam\\steam.exe".to_string(),
        ];
        assert_eq!(pick_launcher(exe, &parents, WIN), "");
    }

    #[test]
    fn pin_matches_launcher_and_groups_with_it() {
        let pin = AppId {
            exe: "c:\\steam\\steam.exe".into(),
            ..Default::default()
        };
        let helper = AppId {
            exe: "c:\\steam\\bin\\steamwebhelper.exe".into(),
            launcher: "c:\\steam\\steam.exe".into(),
            ..Default::default()
        };
        assert!(pin.matches(&helper));
        assert_eq!(helper.key(), pin.key());
    }

    #[test]
    fn steam_window_with_its_own_id_matches_by_relaunch_or_launcher() {
        let pin = AppId {
            exe: "c:\\steam\\steam.exe".into(),
            ..Default::default()
        };
        let mut w = AppId {
            aumid: "valve.steam.client".into(),
            exe: "c:\\steam\\bin\\steamwebhelper.exe".into(),
            relaunch: "c:\\steam\\steam.exe".into(),
            ..Default::default()
        };
        assert!(pin.matches(&w));
        w.relaunch.clear();
        assert!(!pin.matches(&w));
        w.launcher = "c:\\steam\\steam.exe".into();
        assert!(pin.matches(&w));
    }

    #[test]
    fn different_ids_need_a_link() {
        let pin = AppId {
            aumid: "a".into(),
            exe: "c:\\x\\x.exe".into(),
            ..Default::default()
        };
        let w = AppId {
            aumid: "b".into(),
            exe: "c:\\x\\x.exe".into(),
            ..Default::default()
        };
        assert!(!pin.matches(&w));
    }

    #[test]
    fn squirrel_versions_match_their_stub() {
        let pin = AppId {
            aumid: "com.squirrel.firebot.firebotv5".into(),
            exe: "c:\\users\\y\\appdata\\local\\firebot\\firebot v5.exe".into(),
            ..Default::default()
        };
        let w = AppId {
            exe: "c:\\users\\y\\appdata\\local\\firebot\\app-5.67.0\\firebot v5.exe".into(),
            ..Default::default()
        };
        assert!(pin.matches(&w));
        assert!(!same_program("c:\\a\\app-x\\a.exe", "c:\\a\\a.exe"));
    }

    #[test]
    fn relaunch_program_needs_a_full_exe_path() {
        assert_eq!(
            relaunch_program("\"C:\\Program Files (x86)\\Steam\\steam.exe\""),
            "c:\\program files (x86)\\steam\\steam.exe"
        );
        assert_eq!(
            relaunch_program("C:\\Program Files (x86)\\Steam\\steam.exe"),
            "c:\\program files (x86)\\steam\\steam.exe"
        );
        assert_eq!(
            relaunch_program("C:\\A b\\x.exe --flag C:\\y.exe"),
            "c:\\a b\\x.exe"
        );
        assert_eq!(relaunch_program("steam.exe -silent"), "");
        assert_eq!(relaunch_program(""), "");
    }

    #[test]
    fn implied_ids_split() {
        assert_eq!(
            split_implied_id("{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\\Steam\\steam.exe"),
            Some(("7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E", "Steam\\steam.exe"))
        );
        assert_eq!(
            split_implied_id("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
            None
        );
        assert_eq!(
            split_implied_id("{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\\doc.txt"),
            None
        );
    }
}
