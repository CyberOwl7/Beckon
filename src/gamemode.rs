//! Game and full-screen detection. While a game or other full-screen app has
//! the focus on a monitor, Beckon keeps its bar down there and lets the game
//! have the menu's double-click. A bar that is always up also stays away while
//! the app only shows there and the focus is on another monitor. Windowed games get their double-clicks too:
//! a game is an app in Windows' own game list (the Game Bar's) or installed
//! in a game store's library folder. The Windows key and Beckon's keyboard
//! shortcuts still work, because they are pressed on purpose.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic,
    IsWindowVisible, IsZoomed, WindowFromPoint, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WS_CAPTION, WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_THICKFRAME,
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
/// Registered message with which other programs ask Beckon's main window
/// whether the window in WPARAM is a game. Oopskey uses it to pause.
pub const IS_GAME_MESSAGE: PCWSTR = w!("Beckon.IsGame");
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

/// True when a full-screen app is what `monitor` shows, whether it has the
/// focus or the user is working on another monitor. For bars that are always
/// up. Looks at the windows each time, so not for the mouse hook.
pub fn shown_on(monitor: HMONITOR) -> bool {
    enabled() && (active_on(monitor) || covered(monitor))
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
        is_game_window(GetAncestor(w, GA_ROOT))
    }
}

/// True when this top-level window belongs to a game, full screen or not. The
/// answer is kept for the last window asked about.
fn is_game_window(root: HWND) -> bool {
    if root.is_invalid() || crate::util::is_own(root) || unsafe { is_desktop(root) } {
        return false;
    }
    let pid = crate::util::pid_of(root);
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

/// Answers another program on this PC that asks whether a window is a game
/// (the message `IS_GAME_MESSAGE`): 2 for yes, 1 for no. 0 is what Windows
/// answers for a Beckon that doesn't know the message. A game is one that
/// `is_game_exe` knows, or whatever has exclusive Direct3D full screen. Other
/// full-screen apps (a browser, a slide show) aren't games. Doesn't depend on
/// the settings, which are about Beckon's own bar and menu.
pub fn answer_is_game(window: HWND) -> isize {
    let exclusive = || unsafe {
        window == GetForegroundWindow()
            && SHQueryUserNotificationState().unwrap_or_default() == QUNS_RUNNING_D3D_FULL_SCREEN
    };
    if is_game_window(window) || exclusive() {
        2
    } else {
        1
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
        if fg.is_invalid() || crate::util::is_own(fg) || is_desktop(fg) {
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
        if exclusive || (!IsZoomed(fg).as_bool() && covers(fg, mon)) {
            Some(mon.0 as isize)
        } else {
            None
        }
    }
}

/// The window reaches all edges of the monitor, as a borderless full-screen
/// window does. With nothing docked, a maximized window does too.
unsafe fn covers(hwnd: HWND, mon: HMONITOR) -> bool {
    let Some(mi) = crate::monitors::info(mon) else {
        return false;
    };
    let m = mi.rcMonitor;
    let mut r = RECT::default();
    GetWindowRect(hwnd, &mut r).is_ok()
        && r.left <= m.left
        && r.top <= m.top
        && r.right >= m.right
        && r.bottom >= m.bottom
}

/// A maximized window that dropped its title bar and frame is full screen:
/// browsers and players that were maximized before keep that state.
fn full_screen_look(maximized: bool, style: WINDOW_STYLE) -> bool {
    !maximized || !(style.contains(WS_CAPTION) || style.contains(WS_THICKFRAME))
}

/// What counts about a window when looking for what a monitor shows.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// Full screen on the monitor asked about.
    covers: bool,
    /// On that monitor.
    here: bool,
    focused: bool,
    topmost: bool,
    layered: bool,
}

/// Whether this window decides what the monitor shows: Some(true) for a
/// full-screen app, Some(false) for an ordinary window in front, None to look
/// at the window behind it.
fn decides(w: Seen) -> Option<bool> {
    if w.topmost && !w.focused && (w.layered || !w.covers) {
        // Recording and chat overlays, and small windows kept on top (picture
        // in picture), don't end what is full screen behind them.
        return None;
    }
    if w.covers {
        Some(true)
    } else {
        w.here.then_some(false)
    }
}

fn see(hwnd: HWND, monitor: HMONITOR, focused: HWND) -> Seen {
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        Seen {
            covers: full_screen_look(IsZoomed(hwnd).as_bool(), style) && covers(hwnd, monitor),
            here: MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) == monitor,
            focused: hwnd == focused,
            topmost: ex.contains(WS_EX_TOPMOST),
            layered: ex.contains(WS_EX_LAYERED),
        }
    }
}

/// What the full-screen check makes of a window on `monitor`, in words for a
/// problem report.
pub fn explain(hwnd: HWND, monitor: HMONITOR) -> Vec<&'static str> {
    let mut out = Vec::new();
    unsafe {
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let seen = see(hwnd, monitor, GetForegroundWindow());
        for (is, word) in [
            (IsZoomed(hwnd).as_bool(), "maximized"),
            (style.contains(WS_CAPTION), "title bar"),
            (style.contains(WS_THICKFRAME), "frame"),
            (seen.topmost, "topmost"),
            (seen.layered, "layered"),
            (ex.contains(WS_EX_TRANSPARENT), "clicks go through"),
            (covers(hwnd, monitor), "covers the monitor"),
        ] {
            if is {
                out.push(word);
            }
        }
        out.push(
            if !crate::winlist::is_task_window(hwnd)
                || is_desktop(hwnd)
                || ex.contains(WS_EX_TRANSPARENT)
            {
                "ignored"
            } else {
                match decides(seen) {
                    Some(true) => "FULL SCREEN",
                    Some(false) => "ordinary",
                    None => "looked past",
                }
            },
        );
    }
    out
}

/// The same, for the monitor the window is on.
pub fn explain_where_it_is(hwnd: HWND) -> Vec<&'static str> {
    explain(hwnd, unsafe {
        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL)
    })
}

/// Whether the front app window on `monitor` is full screen.
pub fn covered(monitor: HMONITOR) -> bool {
    struct Look {
        monitor: HMONITOR,
        focused: HWND,
        found: bool,
    }
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
        let look = &mut *(data.0 as *mut Look);
        // Cloaked first: such windows aren't on screen, and asking whether
        // they are on another desktop is slow.
        if !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || crate::winlist::is_cloaked(hwnd)
            || !crate::winlist::is_task_window(hwnd)
            || is_desktop(hwnd)
        {
            return true.into();
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        if ex.contains(WS_EX_TRANSPARENT) {
            return true.into(); // clicks go through it: an overlay
        }
        let verdict = decides(see(hwnd, look.monitor, look.focused));
        look.found = verdict == Some(true);
        verdict.is_none().into()
    }
    let mut look = Look {
        monitor,
        focused: unsafe { GetForegroundWindow() },
        found: false,
    };
    // Front to back. Stopping early counts as an error.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut look as *mut _ as isize));
    }
    look.found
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
    use super::*;

    #[test]
    fn the_front_window_decides_what_a_monitor_shows() {
        let full = Seen {
            covers: true,
            here: true,
            ..Default::default()
        };
        let small = Seen {
            here: true,
            ..Default::default()
        };
        // With or without the focus.
        assert_eq!(decides(full), Some(true));
        assert_eq!(
            decides(Seen {
                focused: true,
                ..full
            }),
            Some(true)
        );
        assert_eq!(decides(small), Some(false));
        // Windows of other monitors say nothing, unless they span this one.
        assert_eq!(decides(Seen::default()), None);
        assert_eq!(
            decides(Seen {
                here: false,
                ..full
            }),
            Some(true)
        );
        // A small window kept on top only counts while it is worked in.
        let on_top = Seen {
            topmost: true,
            ..small
        };
        assert_eq!(decides(on_top), None);
        assert_eq!(
            decides(Seen {
                focused: true,
                ..on_top
            }),
            Some(false)
        );
        // A see-through overlay isn't full screen; a player kept on top is.
        let player = Seen {
            topmost: true,
            ..full
        };
        assert_eq!(decides(player), Some(true));
        assert_eq!(
            decides(Seen {
                layered: true,
                ..player
            }),
            None
        );
    }

    #[test]
    fn a_maximized_window_is_full_screen_only_without_its_frame() {
        assert!(full_screen_look(false, WS_CAPTION | WS_THICKFRAME));
        assert!(!full_screen_look(true, WS_CAPTION | WS_THICKFRAME));
        assert!(!full_screen_look(true, WS_THICKFRAME));
        assert!(full_screen_look(true, WINDOW_STYLE(0)));
    }

    #[test]
    fn beckons_desktop_is_a_desktop() {
        let class = unsafe { crate::desktop::CLASS.to_string() }.unwrap();
        assert!(super::desktop_class(&class));
        assert!(!super::desktop_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn games_are_told_by_their_folder() {
        assert!(is_game_exe(
            r"d:\steam\steamapps\common\portal 2\portal2.exe"
        ));
        assert!(is_game_exe(
            r"c:\program files\epic games\fortnite\game.exe"
        ));
        assert!(!is_game_exe(
            r"c:\program files\epic games\launcher\epicgameslauncher.exe"
        ));
        assert!(!is_game_exe(r"c:\windows\notepad.exe"));
    }

    #[test]
    fn a_window_that_is_no_game_gets_a_no() {
        // Not 0, which would mean that this Beckon can't tell.
        assert_eq!(answer_is_game(HWND::default()), 1);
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
