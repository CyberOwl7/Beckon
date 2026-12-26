//! Game and full-screen detection. While a game or other full-screen app has
//! the focus on a monitor, Beckon keeps its bar down there and lets the game
//! have the menu's double-click. Windowed games get their double-clicks too:
//! a game is an app in Windows' own game list (the Game Bar's) or installed
//! in a game store's library folder. The Windows key and Beckon's keyboard
//! shortcuts still work, because they are pressed on purpose.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsZoomed,
    WindowFromPoint, GA_ROOT,
};

static ENABLED: AtomicBool = AtomicBool::new(true);
static MIDDLE_CLICK: AtomicBool = AtomicBool::new(false);
/// Cached answer: the monitor a game covers (0 = none) and when it was checked.
static CACHED_MON: AtomicIsize = AtomicIsize::new(0);
static CACHED_AT: AtomicU64 = AtomicU64::new(0);
const CACHE_MS: u64 = 250;

/// Windows' game list (lowercase exe paths) and when it was read (ms, 0 = never).
static GAME_EXES: Mutex<(u64, Option<HashSet<String>>)> = Mutex::new((0, None));
static LIST_LOADING: AtomicBool = AtomicBool::new(false);
/// How old the game list may get before it is read again (in the background).
const LIST_MS: u64 = 5 * 60 * 1000;
/// Where Windows keeps the games the Game Bar has recognized.
const GAME_STORE: &str = r"System\GameConfigStore\Children";
/// The last window checked for being a game: (root window, process id, game).
static LAST_WINDOW: Mutex<(isize, u32, bool)> = Mutex::new((0, 0, false));

/// Applies the settings: stay hidden in games, and whether the menu's
/// double-click (right or wheel) still opens it there.
pub fn set_options(enabled: bool, middle_click_in_games: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    MIDDLE_CLICK.store(middle_click_in_games, Ordering::Relaxed);
    CACHED_AT.store(0, Ordering::Relaxed);
    // Once is enough: `is_game_exe` reads an old list again.
    if GAME_EXES.lock().unwrap_or_else(|e| e.into_inner()).0 == 0 {
        load_game_list();
    }
}

/// "Stay hidden in full-screen apps and games" is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// True when a game or full-screen app has the focus on `monitor`.
pub fn active_on(monitor: HMONITOR) -> bool {
    ENABLED.load(Ordering::Relaxed) && game_monitor().is_some_and(|m| m == monitor.0 as isize)
}

/// True when a game or full-screen app has the focus on any monitor, whether
/// or not "stay hidden in full-screen apps" is on.
pub fn fullscreen_now() -> bool {
    game_monitor().is_some()
}

/// True when a game or full-screen app has the focus on the monitor under `pt`.
pub fn active_at(pt: POINT) -> bool {
    let m = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONULL) };
    !m.is_invalid() && active_on(m)
}

/// True when the menu's double-click at `pt` should go to the game instead:
/// a full-screen game has that monitor, or the window under the pointer is a
/// game, windowed or not.
pub fn blocks_menu_click(pt: POINT) -> bool {
    !MIDDLE_CLICK.load(Ordering::Relaxed) && (active_at(pt) || game_at(pt))
}

/// True when the window under `pt` belongs to a game. Cheap enough for the
/// mouse hook: the answer is kept for the last window asked about.
fn game_at(pt: POINT) -> bool {
    unsafe {
        let w = WindowFromPoint(pt);
        if w.is_invalid() {
            return false;
        }
        let root = GetAncestor(w, GA_ROOT);
        if root.is_invalid() || is_ours(root) || is_desktop(root) {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(root, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let key = root.0 as isize;
        {
            let last = LAST_WINDOW.lock().unwrap_or_else(|e| e.into_inner());
            if last.0 == key && last.1 == pid {
                return last.2;
            }
        }
        let game = crate::util::exe_of_pid(pid).is_some_and(|e| is_game_exe(&e.to_lowercase()));
        *LAST_WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = (key, pid, game);
        game
    }
}

/// True for an exe (lowercase full path) in Windows' game list or in a game
/// store's library folder. Store launchers themselves aren't games.
fn is_game_exe(exe: &str) -> bool {
    const LIBRARIES: [&str; 9] = [
        r"\steamapps\common\",
        r"\epic games\",
        r"\gog galaxy\games\",
        r"\gog games\",
        r"\xboxgames\",
        r"\riot games\",
        r"\ubisoft game launcher\games\",
        r"\ea games\",
        r"\amazon games\library\",
    ];
    const LAUNCHERS: [&str; 2] = [r"\epic games\launcher\", r"\riot games\riot client\"];
    if LIBRARIES.iter().any(|l| exe.contains(l)) && !LAUNCHERS.iter().any(|l| exe.contains(l)) {
        return true;
    }
    let (listed, stale) = {
        let list = GAME_EXES.lock().unwrap_or_else(|e| e.into_inner());
        let listed = list.1.as_ref().is_some_and(|s| s.contains(exe));
        (listed, now_ms().saturating_sub(list.0) >= LIST_MS)
    };
    if stale {
        // Read again in the background; verdicts are redone once it's in.
        load_game_list();
    }
    listed
}

/// Reads Windows' game list on a background thread (it can hold hundreds of
/// entries; the mouse hook must not wait for the registry).
fn load_game_list() {
    if LIST_LOADING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("game list".into())
        .spawn(|| {
            let mut set = HashSet::new();
            for child in crate::privacy::subkeys(GAME_STORE) {
                let path = format!(r"{GAME_STORE}\{child}");
                if let Some(exe) = crate::util::reg_string(
                    windows::Win32::System::Registry::HKEY_CURRENT_USER,
                    &windows::core::HSTRING::from(path),
                    windows::core::w!("MatchedExeFullPath"),
                ) {
                    if !exe.is_empty() {
                        set.insert(exe.to_lowercase());
                    }
                }
            }
            tracing::debug!(games = set.len(), "game list read");
            *GAME_EXES.lock().unwrap_or_else(|e| e.into_inner()) = (now_ms().max(1), Some(set));
            // Verdicts made with the old list are redone.
            *LAST_WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0, false);
            LIST_LOADING.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        LIST_LOADING.store(false, Ordering::Release);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Forgets the cached answer (the focused window just moved or resized).
pub fn invalidate() {
    CACHED_AT.store(0, Ordering::Relaxed);
}

/// The monitor the focused full-screen window covers, cached briefly so the
/// mouse hook and the 100 ms bar poll stay cheap.
fn game_monitor() -> Option<isize> {
    let now = now_ms();
    let at = CACHED_AT.load(Ordering::Relaxed);
    if at != 0 && now.saturating_sub(at) < CACHE_MS {
        let m = CACHED_MON.load(Ordering::Relaxed);
        return (m != 0).then_some(m);
    }
    let m = detect().unwrap_or(0);
    CACHED_MON.store(m, Ordering::Relaxed);
    CACHED_AT.store(now.max(1), Ordering::Relaxed);
    (m != 0).then_some(m)
}

fn detect() -> Option<isize> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || is_ours(fg) || is_desktop(fg) {
            return None;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONULL);
        if mon.is_invalid() {
            return None;
        }
        // Windows' own verdict: exclusive Direct3D full screen or presentation
        // mode. Its "busy" state isn't trusted alone, since any always-on-top
        // full-screen overlay sets it; the focused window must cover its
        // monitor (borderless full screen) for that.
        let state = SHQueryUserNotificationState().unwrap_or_default();
        let exclusive = state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE;
        if exclusive || covers(fg, mon) {
            Some(mon.0 as isize)
        } else {
            None
        }
    }
}

/// A borderless full-screen window: covers its whole monitor without being
/// maximized (maximized windows are ordinary windows).
unsafe fn covers(fg: HWND, mon: HMONITOR) -> bool {
    if IsZoomed(fg).as_bool() {
        return false;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(mon, &mut mi).as_bool() {
        return false;
    }
    let m = mi.rcMonitor;
    let mut r = RECT::default();
    GetWindowRect(fg, &mut r).is_ok()
        && r.left <= m.left
        && r.top <= m.top
        && r.right >= m.right
        && r.bottom >= m.bottom
}

pub unsafe fn is_ours(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    pid == std::process::id()
}

pub unsafe fn is_desktop(hwnd: HWND) -> bool {
    let name = crate::util::class_name(hwnd);
    desktop_class(&name) || name == "Shell_TrayWnd"
}

/// Whether windows of this class are the desktop: Explorer's, the shell
/// window's, or Beckon's own with the wallpaper. They fill the screen but are
/// never a full-screen app.
pub fn desktop_class(name: &str) -> bool {
    matches!(name, "Progman" | "WorkerW" | "Beckon.Desktop")
}

#[cfg(test)]
mod tests {
    #[test]
    fn beckons_desktop_is_a_desktop() {
        let class = unsafe { crate::desktop::CLASS.to_string() }.unwrap();
        assert!(super::desktop_class(&class));
        assert!(!super::desktop_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn disabled_never_blocks() {
        super::set_options(false, false);
        assert!(!super::active_at(windows::Win32::Foundation::POINT {
            x: 0,
            y: 0
        }));
    }
}
