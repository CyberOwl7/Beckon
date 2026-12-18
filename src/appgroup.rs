//! Which app a window or a pin belongs to, so the bar shows one entry per app.
//!
//! A window's app is its AppUserModelID (set by the app on the window or by
//! its package) or else its program path. A pin's app comes from the shell:
//! the AppUserModelID and target program of a `shell:AppsFolder` entry or a
//! shortcut, or the program itself. A pin matches a window when both have an
//! AppUserModelID and they agree, or otherwise when the program paths agree.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_Link_Arguments, PKEY_Link_TargetParsingPath,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{IShellItem2, SHCreateItemFromParsingName};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

use crate::winlist::WindowInfo;

/// An app's identity: AppUserModelID and program path, both lowercase, either may be empty.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct AppId {
    pub aumid: String,
    pub exe: String,
}

impl AppId {
    /// The grouping key for windows.
    fn key(&self) -> String {
        if !self.aumid.is_empty() {
            format!("id:{}", self.aumid)
        } else {
            format!("exe:{}", self.exe)
        }
    }

    fn matches(&self, other: &AppId) -> bool {
        if !self.aumid.is_empty() && !other.aumid.is_empty() {
            return self.aumid == other.aumid;
        }
        !self.exe.is_empty() && self.exe == other.exe
    }

    pub fn is_empty(&self) -> bool {
        self.aumid.is_empty() && self.exe.is_empty()
    }
}

thread_local! {
    /// Window identities: (id, when the window was first seen, when read).
    static WINDOWS: RefCell<HashMap<isize, (AppId, Instant, Instant)>> = RefCell::new(HashMap::new());
    static PINS: RefCell<HashMap<String, AppId>> = RefCell::new(HashMap::new());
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
    let id = AppId {
        aumid: window_aumid(hwnd).to_lowercase(),
        exe: crate::icons::exe_path(hwnd)
            .unwrap_or_default()
            .to_lowercase(),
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
    if let Some(id) = PINS.with(|p| p.borrow().get(&pin.target).cloned()) {
        return id;
    }
    let id = resolve_target(&pin.target);
    PINS.with(|p| p.borrow_mut().insert(pin.target.clone(), id.clone()));
    id
}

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

fn resolve_target(target: &str) -> AppId {
    let lower = target.to_lowercase();
    if lower.ends_with(".exe") && !lower.starts_with("shell:") {
        return AppId {
            aumid: String::new(),
            exe: lower,
        };
    }
    let mut id = AppId::default();
    unsafe {
        let Ok(item) =
            SHCreateItemFromParsingName::<_, _, IShellItem2>(&HSTRING::from(target), None)
        else {
            return id;
        };
        if let Ok(p) = item.GetString(&PKEY_AppUserModel_ID) {
            id.aumid = take_pwstr(p).to_lowercase();
        }
        // A shortcut with arguments (explorer.exe C:\Projects, cmd /k ...) opens
        // something specific: it doesn't stand for every window of that program.
        // Plain --flags (browsers' --profile-directory=...) don't count.
        let has_args = item
            .GetString(&PKEY_Link_Arguments)
            .map(|p| {
                split_args(&take_pwstr(p))
                    .iter()
                    .any(|a| !a.starts_with("--"))
            })
            .unwrap_or(false);
        if !has_args {
            if let Ok(p) = item.GetString(&PKEY_Link_TargetParsingPath) {
                let path = take_pwstr(p).to_lowercase();
                if path.ends_with(".exe") {
                    id.exe = path;
                }
            }
        }
    }
    // A shell:AppsFolder entry is named by its ID.
    if id.aumid.is_empty() {
        if let Some(rest) = lower.strip_prefix("shell:appsfolder\\") {
            if !rest.ends_with(".exe") {
                id.aumid = rest.to_string();
            }
        }
    }
    id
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
        if let Some(i) = pin_ids.iter().position(|p| !p.is_empty() && p.matches(&id)) {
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

/// Starts another window of the app behind `hwnd` (middle-click on its entry).
pub fn new_window(hwnd: HWND) {
    let id = of_window(hwnd);
    if !id.aumid.is_empty() && !id.aumid.contains('\\') {
        crate::apps::open(&format!("shell:AppsFolder\\{}", id.aumid));
    } else if let Some(exe) = crate::icons::exe_path(hwnd) {
        crate::apps::open(&exe);
    }
}
