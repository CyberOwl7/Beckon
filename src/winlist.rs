//! The list of open app windows (what Alt+Tab would show), kept current by
//! WinEvent hooks: any relevant event schedules one cheap re-scan.

use std::cell::RefCell;

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util;

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub hwnd: HWND,
    pub title: String,
    pub monitor: HMONITOR,
    pub minimized: bool,
    /// Program file name, e.g. "firefox.exe".
    pub exe: String,
}

#[derive(Default)]
struct Tracker {
    windows: Vec<WindowInfo>,
    active: Option<HWND>,
    /// Window handles, most recently active first.
    mru: Vec<isize>,
    hooks: Vec<HWINEVENTHOOK>,
    notify: isize,
    /// The listed window in front, since when, and its app.
    in_front: Option<(HWND, std::time::Instant, crate::appgroup::AppId)>,
}

thread_local! {
    static TRACKER: RefCell<Tracker> = RefCell::new(Tracker::default());
}

/// Posted to the main window when the list may have changed.
/// Its wParam is `TITLES_ONLY` when only window titles (or icons) changed.
pub const WM_BECKON_WINDOWS_DIRTY: u32 = WM_APP + 7;
pub const TITLES_ONLY: usize = 1;

/// What a look at the changed titles found (`refresh_titles`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Titles {
    /// Nothing the bar shows.
    Same,
    /// Titles only: same windows, same apps.
    Changed,
    /// More than that: a window left the list, or belongs to another app now.
    More,
}

thread_local! {
    /// Listed windows that said their title or icon changed, not looked at yet.
    static RETITLED: std::cell::RefCell<Vec<isize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Reads the titles of the windows that said theirs changed, without looking
/// at any other window. A terminal's or browser's spinner changes its title
/// many times a second; a full `refresh` for each was most of the work then.
pub fn refresh_titles() -> Titles {
    let mut out = Titles::Same;
    for h in RETITLED.with(|r| std::mem::take(&mut *r.borrow_mut())) {
        let hwnd = util::isize_to_hwnd(h);
        // Without a title (or hidden) it leaves the bar.
        if !is_task_window(hwnd) {
            return Titles::More;
        }
        let title = crate::util::window_text(hwnd);
        let changed = TRACKER.with(|t| {
            let mut t = t.borrow_mut();
            let w = t.windows.iter_mut().find(|w| w.hwnd == hwnd)?;
            (w.title != title).then(|| w.title = title)
        });
        if changed.is_none() {
            continue;
        }
        // Apps often switch identity with the title (browser profiles, web
        // apps): read it again.
        if crate::appgroup::reread_window(hwnd) {
            return Titles::More;
        }
        out = Titles::Changed;
    }
    out
}

/// Snapshot of the current list, in first-seen order.
pub fn windows() -> Vec<WindowInfo> {
    TRACKER.with(|t| t.borrow().windows.clone())
}

/// The tracked windows' handles (without copying the whole list).
pub fn handles() -> Vec<isize> {
    TRACKER.with(|t| {
        let t = t.borrow();
        t.windows.iter().map(|w| w.hwnd.0 as isize).collect()
    })
}

/// The title of one tracked window (without copying the whole list).
pub fn title_of(hwnd: HWND) -> Option<String> {
    TRACKER.with(|t| {
        t.borrow()
            .windows
            .iter()
            .find(|w| w.hwnd == hwnd)
            .map(|w| w.title.clone())
    })
}

/// Windows ordered by most recent activation (the active window first).
pub fn windows_mru() -> Vec<WindowInfo> {
    TRACKER.with(|t| {
        let t = t.borrow();
        let mut list = t.windows.clone();
        list.sort_by_key(|w| {
            t.mru
                .iter()
                .position(|h| *h == w.hwnd.0 as isize)
                .unwrap_or(usize::MAX)
        });
        list
    })
}

/// Windows for the Alt+Tab switcher, most recently used first: those on the
/// current desktop, or on every desktop with `all`.
pub fn switchable(all: bool) -> Vec<WindowInfo> {
    let before = ALL_DESKTOPS.with(|c| c.replace(all));
    let mut found: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut found as *mut _ as isize));
    }
    ALL_DESKTOPS.with(|c| c.set(before));
    let mru = TRACKER.with(|t| t.borrow().mru.clone());
    let mut list: Vec<WindowInfo> = found
        .into_iter()
        .map(|h| WindowInfo {
            hwnd: h,
            title: crate::util::window_text(h),
            monitor: unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) },
            minimized: unsafe { IsIconic(h).as_bool() },
            exe: String::new(),
        })
        .collect();
    // Known windows by recent use; the rest keep Windows' z-order (EnumWindows order).
    list.sort_by_key(|w| {
        mru.iter()
            .position(|h| *h == w.hwnd.0 as isize)
            .unwrap_or(usize::MAX)
    });
    list
}

pub fn active() -> Option<HWND> {
    TRACKER.with(|t| t.borrow().active)
}

thread_local! {
    static ALL_DESKTOPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// List windows from every virtual desktop (true) or only the current one.
pub fn set_all_desktops(on: bool) {
    ALL_DESKTOPS.with(|c| c.set(on));
}

fn cloak_reason(hwnd: HWND) -> u32 {
    let mut cloaked = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
    }
    cloaked
}

pub fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

/// True for windows that belong on a taskbar.
pub fn is_task_window(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let app_window = ex.contains(WS_EX_APPWINDOW);
        if !app_window && (ex.contains(WS_EX_TOOLWINDOW) || ex.contains(WS_EX_NOACTIVATE)) {
            return false;
        }
        if !app_window {
            if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                if !owner.is_invalid() {
                    return false;
                }
            }
        }
        if is_cloaked(hwnd) {
            // Windows on other virtual desktops are cloaked by the shell.
            let other_desktop = ALL_DESKTOPS.with(|c| c.get())
                && cloak_reason(hwnd) == 2 // DWM_CLOAKED_SHELL
                && crate::vdesk::on_other_desktop(hwnd);
            if !other_desktop {
                return false;
            }
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        // Beckon's own windows stay off the bar, except its settings window.
        if pid == std::process::id() && crate::util::class_name(hwnd) != crate::settings::CLASS {
            return false;
        }
        if GetWindowTextLengthW(hwnd) == 0 {
            return false;
        }
        let class = crate::util::class_name(hwnd);
        !crate::gamemode::desktop_class(&class)
            && !matches!(class.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, data: LPARAM) -> BOOL {
    let out = &mut *(data.0 as *mut Vec<HWND>);
    if is_task_window(hwnd) {
        out.push(hwnd);
    }
    BOOL(1)
}

/// The window of `list` that `hwnd` belongs to: itself, or the nearest of its
/// owners. (Some listed windows have a hidden owner that is not listed.)
pub fn listed_for(hwnd: HWND, list: &[HWND]) -> Option<HWND> {
    if hwnd.is_invalid() {
        return None;
    }
    let mut h = unsafe { GetAncestor(hwnd, GA_ROOT) };
    // Owners don't go in circles, but the chain is another app's to change.
    for _ in 0..16 {
        if h.is_invalid() {
            return None;
        }
        if list.contains(&h) {
            return Some(h);
        }
        h = unsafe { GetWindow(h, GW_OWNER) }.ok()?;
    }
    None
}

/// Re-scans all top-level windows. Returns true if anything visible changed.
pub fn refresh() -> bool {
    let mut found: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut found as *mut _ as isize));
    }
    // Every title is read below.
    RETITLED.with(|r| r.borrow_mut().clear());
    let fg = unsafe { GetForegroundWindow() };
    let active = listed_for(fg, &found)
        .or_else(|| (!fg.is_invalid()).then(|| unsafe { GetAncestor(fg, GA_ROOTOWNER) }))
        .filter(|h| !h.is_invalid());
    let changed = TRACKER.with(|t| {
        let mut t = t.borrow_mut();
        let before: Vec<(isize, String, isize, bool)> = t
            .windows
            .iter()
            .map(|w| {
                (
                    w.hwnd.0 as isize,
                    w.title.clone(),
                    w.monitor.0 as isize,
                    w.minimized,
                )
            })
            .collect();
        // Keep first-seen order: existing windows stay in place, new ones are appended.
        t.windows.retain(|w| found.contains(&w.hwnd));
        for h in &found {
            if !t.windows.iter().any(|w| w.hwnd == *h) {
                let exe = crate::icons::exe_path(*h)
                    .and_then(|p| p.rsplit('\\').next().map(str::to_string))
                    .unwrap_or_default();
                t.windows.push(WindowInfo {
                    hwnd: *h,
                    title: String::new(),
                    monitor: HMONITOR::default(),
                    minimized: false,
                    exe,
                });
            }
        }
        for w in t.windows.iter_mut() {
            let title = crate::util::window_text(w.hwnd);
            if title != w.title {
                // Apps often switch identity with the title (browser profiles,
                // web apps): read it again.
                crate::appgroup::forget_window(w.hwnd);
                w.title = title;
            }
            w.monitor = unsafe { MonitorFromWindow(w.hwnd, MONITOR_DEFAULTTONEAREST) };
            w.minimized = unsafe { IsIconic(w.hwnd).as_bool() };
        }
        let after: Vec<(isize, String, isize, bool)> = t
            .windows
            .iter()
            .map(|w| {
                (
                    w.hwnd.0 as isize,
                    w.title.clone(),
                    w.monitor.0 as isize,
                    w.minimized,
                )
            })
            .collect();
        let active_changed = t.active != active;
        t.active = active;
        if let Some(a) = active {
            let a = a.0 as isize;
            t.mru.retain(|h| *h != a);
            t.mru.insert(0, a);
        }
        let alive: Vec<isize> = t.windows.iter().map(|w| w.hwnd.0 as isize).collect();
        t.mru.retain(|h| alive.contains(h));
        before != after || active_changed
    });
    count_use(active);
    changed
}

/// Search puts apps whose windows are used often or were used lately first:
/// when another window comes to the front, the one before has been used.
fn count_use(active: Option<HWND>) {
    let now = std::time::Instant::now();
    let before = TRACKER.with(|t| {
        let mut t = t.borrow_mut();
        if t.in_front.as_ref().map(|f| f.0) == active {
            return None;
        }
        t.in_front.take()
    });
    if let Some((hwnd, since, id)) = before {
        // Its app may have said who it is only after it came to the front.
        let id = Some(crate::appgroup::of_window(hwnd))
            .filter(|i| !i.is_empty())
            .unwrap_or(id);
        let app = crate::apps::with(|apps| crate::rank::habit_of_window(&id, apps));
        crate::learn::used(&app, now.duration_since(since).as_secs());
    }
    let listed = |h: &HWND| TRACKER.with(|t| t.borrow().windows.iter().any(|w| w.hwnd == *h));
    let next = active.filter(|h| {
        let known = TRACKER.with(|t| t.borrow().in_front.as_ref().map(|f| f.0) == Some(*h));
        !known && listed(h) && crate::util::class_name(*h) != crate::settings::CLASS
    });
    if let Some(h) = next {
        let id = crate::appgroup::of_window(h);
        TRACKER.with(|t| t.borrow_mut().in_front = Some((h, now, id)));
    }
}

unsafe extern "system" fn event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let _probe = crate::stats::probe("window events");
    // Only whole top-level windows matter, never their child objects.
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        crate::snapshot::on_foreground(hwnd);
        crate::trail::focus(hwnd);
        follow_focus(hwnd);
        fullscreen_check();
        crate::bar::focus_changed();
    }
    if event != EVENT_SYSTEM_FOREGROUND {
        // Apps create, show, hide and rename windows all the time (tooltips,
        // popups, browser internals). Only a tracked window, or one that now
        // qualifies for the bar, can change what we show; anything else would
        // cost a full re-scan for nothing.
        let tracked = TRACKER.with(|t| t.borrow().windows.iter().any(|w| w.hwnd == hwnd));
        if !tracked {
            // Moves are the most frequent of all: tracked windows only.
            // A closing tray-icon window still matters: its icon must go.
            let tray_gone = event == EVENT_OBJECT_DESTROY && crate::tray::owns(hwnd.0 as isize);
            if !tray_gone && (event == EVENT_OBJECT_LOCATIONCHANGE || !is_task_window(hwnd)) {
                return;
            }
        }
    }
    let target = util::isize_to_hwnd(TRACKER.with(|t| t.borrow().notify));
    let _ = PostMessageW(Some(target), WM_BECKON_WINDOWS_DIRTY, WPARAM(0), LPARAM(0));
}

/// Starts tracking. `notify` receives WM_BECKON_WINDOWS_DIRTY.
pub fn start(notify: HWND) {
    TRACKER.with(|t| t.borrow_mut().notify = notify.0 as isize);
    // Windows created, closed, shown, hidden, renamed or moved to another
    // monitor come from the shell hook, which (like Explorer's taskbar) only
    // hears about taskbar windows. The global WinEvent hooks for those fired
    // for every control and the pointer in every app, thousands a minute.
    let shell = start_shell_hook();
    let mut ranges = vec![
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];
    if !shell {
        tracing::warn!("shell hook unavailable: watching all window events");
        ranges.extend([
            (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        ]);
    }
    let hooks: Vec<HWINEVENTHOOK> = ranges
        .iter()
        .map(|(a, b)| unsafe {
            SetWinEventHook(
                *a,
                *b,
                None,
                Some(event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        })
        .filter(|h| !h.is_invalid())
        .collect();
    TRACKER.with(|t| t.borrow_mut().hooks = hooks);
    refresh();
}

// ---------- Full screen ----------
//
// A focused window can go full screen without the focus changing (F11 in a
// browser, a video player's full-screen button, a borderless game). Instead
// of checking every second, Beckon watches moves of the focused app only.

thread_local! {
    /// The move hook on the focused app: (hook, process id).
    static FG_HOOK: std::cell::Cell<(isize, u32)> = const { std::cell::Cell::new((0, 0)) };
    static FULLSCREEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When the full-screen check last ran for a moving window, and the
    /// timer for one more run (0 if none is waiting).
    static FS_LAST: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    static FS_TIMER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Moves the move hook to the process of the newly focused window.
fn follow_focus(hwnd: HWND) {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let (old, old_pid) = FG_HOOK.with(|c| c.get());
    if pid == old_pid && old != 0 {
        return;
    }
    if old != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(old as *mut _));
        }
    }
    let hook = if pid == 0 || pid == std::process::id() {
        0
    } else {
        unsafe {
            SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(focus_moved),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        }
        .0 as isize
    };
    FG_HOOK.with(|c| c.set((hook, if hook != 0 { pid } else { 0 })));
}

unsafe extern "system" fn focus_moved(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd != GetForegroundWindow() {
        return;
    }
    // A drag or resize sends hundreds of these a second: check at once when
    // the last check is 80 ms old, else once more 80 ms from now.
    use std::time::{Duration, Instant};
    const GAP: Duration = Duration::from_millis(80);
    if FS_TIMER.with(|c| c.get()) != 0 {
        return;
    }
    if FS_LAST.with(|c| c.get()).is_none_or(|t| t.elapsed() >= GAP) {
        FS_LAST.with(|c| c.set(Some(Instant::now())));
        let _probe = crate::stats::probe("focused window moved");
        fullscreen_check();
    } else {
        let id = SetTimer(None, 0, GAP.as_millis() as u32, Some(fullscreen_later));
        FS_TIMER.with(|c| c.set(id));
    }
}

unsafe extern "system" fn fullscreen_later(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    FS_TIMER.with(|c| c.set(0));
    FS_LAST.with(|c| c.set(Some(std::time::Instant::now())));
    let _probe = crate::stats::probe("focused window moved");
    fullscreen_check();
}

/// Re-checks whether the focused window is full screen; on a change, tells
/// other apps' app bars (as the shell) and wakes docked bars.
fn fullscreen_check() {
    crate::gamemode::invalidate();
    let now = crate::gamemode::fullscreen_now();
    if FULLSCREEN.with(|c| c.replace(now)) != now {
        crate::trail::note(format!("a full-screen app has the focus={now}"));
        crate::quiet::fullscreen_changed(now);
        if crate::shell::active() {
            crate::appbars::tick();
        }
        crate::bar::focus_changed();
    }
}

// ---------- Shell hook ----------

const SHELL_CLASS: &str = "Beckon.WindowWatch";

thread_local! {
    static SHELL: std::cell::Cell<(isize, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// Creates a hidden window that receives shell hook messages. False if
/// Windows refused (then the WinEvent hooks cover everything, as before).
fn start_shell_hook() -> bool {
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    if SHELL.with(|s| s.get().0) != 0 {
        return true;
    }
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else {
            return false;
        };
        let name = util::wide(SHELL_CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(shell_proc),
            hInstance: instance.into(),
            lpszClassName: util::pcwstr(&name),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let Ok(h) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            util::pcwstr(&name),
            w!("Beckon window watch"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return false;
        };
        let msg = RegisterWindowMessageW(w!("SHELLHOOK"));
        // Elevated apps' windows must reach us too.
        let _ = ChangeWindowMessageFilterEx(h, msg, MSGFLT_ALLOW, None);
        if msg == 0 || !RegisterShellHookWindow(h).as_bool() {
            let _ = DestroyWindow(h);
            return false;
        }
        SHELL.with(|s| s.set((h.0 as isize, msg)));
        true
    }
}

fn stop_shell_hook() {
    let (h, _) = SHELL.with(|s| s.replace((0, 0)));
    if h != 0 {
        unsafe {
            let h = HWND(h as *mut _);
            let _ = DeregisterShellHookWindow(h);
            let _ = DestroyWindow(h);
        }
    }
}

thread_local! {
    /// A window's cached icon was dropped since the last list refresh.
    static ICON_DROPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// True once after a window's icon may have changed: the bars need a repaint
/// even when the window list is the same.
pub fn take_icon_dropped() -> bool {
    ICON_DROPPED.with(|c| c.replace(false))
}

unsafe extern "system" fn shell_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let shell_msg = SHELL.with(|s| s.get().1);
    if msg != 0 && msg == shell_msg {
        let _probe = crate::stats::probe("shell hook");
        // HSHELL_ codes: 1 created (or shown), 2 destroyed (or hidden),
        // 4 activated, 6 redraw (title or icon), 13/14 replaced/replacing,
        // 16 monitor changed, 0x8004 rude activation.
        let mut what = 0;
        if wparam.0 as u32 == 6 {
            let h = HWND(lparam.0 as *mut _);
            if crate::icons::window_redrawn(h) {
                // Drawn with the refresh asked for below, not twice.
                ICON_DROPPED.with(|c| c.set(true));
            }
            if TRACKER.with(|t| t.borrow().windows.iter().any(|w| w.hwnd == h)) {
                what = TITLES_ONLY;
                RETITLED.with(|r| {
                    let mut r = r.borrow_mut();
                    if !r.contains(&lparam.0) {
                        r.push(lparam.0);
                    }
                });
            } else if !is_task_window(h) {
                return LRESULT(0); // not on the bar, and it stays off it
            }
        }
        if matches!(wparam.0 as u32, 1 | 2 | 4 | 6 | 13 | 14 | 16 | 0x8004) {
            let target = util::isize_to_hwnd(TRACKER.with(|t| t.borrow().notify));
            let _ = PostMessageW(
                Some(target),
                WM_BECKON_WINDOWS_DIRTY,
                WPARAM(what),
                LPARAM(0),
            );
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn stop() {
    stop_shell_hook();
    let (fg, _) = FG_HOOK.with(|c| c.replace((0, 0)));
    if fg != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(fg as *mut _));
        }
    }
    let hooks = TRACKER.with(|t| std::mem::take(&mut t.borrow_mut().hooks));
    for h in hooks {
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
}

/// Brings a window to the front, restoring it if minimized.
pub fn activate(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    let _probe = crate::stats::probe("switch to window");
    unsafe {
        if IsIconic(hwnd).as_bool() {
            show_cmd(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd).as_bool() {
            return;
        }
        // Windows refuses focus changes unless the caller owns the foreground input
        // state. Sharing input with the current foreground thread for a moment lifts that.
        let fg = GetForegroundWindow();
        let fg_thread = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        // Not with a hung app's thread: Beckon would hang along with it.
        let attached = fg_thread != 0
            && fg_thread != me
            && !IsHungAppWindow(fg).as_bool()
            && AttachThreadInput(me, fg_thread, true).as_bool();
        // Raised by its own thread, whenever that has time.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
        );
        let raised = SetForegroundWindow(hwnd).as_bool();
        if attached {
            let _ = AttachThreadInput(me, fg_thread, false);
        }
        if !raised {
            // What Alt+Tab uses; it works on windows Beckon may not touch directly.
            SwitchToThisWindow(hwnd, true);
            if GetForegroundWindow() != hwnd {
                tracing::warn!(
                    hwnd = hwnd.0 as isize,
                    attached,
                    "activate: window did not come to the front"
                );
            }
        }
    }
}

pub fn minimize(hwnd: HWND) {
    show_cmd(hwnd, SW_MINIMIZE);
}

pub fn toggle_maximize(hwnd: HWND) {
    unsafe {
        if IsZoomed(hwnd).as_bool() {
            show_cmd(hwnd, SW_RESTORE);
        } else {
            show_cmd(hwnd, SW_MAXIMIZE);
        }
    }
}

/// Whether the window's app answers messages right now, for calls that need
/// the window to be where it belongs before the next step. Those wait for the
/// window's own thread, so on an app that stopped answering they would freeze
/// Beckon with it until the guard restarts Beckon. Costs one round trip, which
/// a busy app makes a long one; waits at most 150 ms.
pub fn responsive(hwnd: HWND) -> bool {
    use windows::Win32::Foundation::{
        GetLastError, SetLastError, ERROR_ACCESS_DENIED, WIN32_ERROR,
    };
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return false;
        }
        SetLastError(WIN32_ERROR(0));
        let answered = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            150,
            None,
        );
        // An admin window may refuse the probe; it is not hung for that.
        answered.0 != 0 || GetLastError() == ERROR_ACCESS_DENIED
    }
}

/// Whether the window is Beckon's own.
fn is_own(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid == std::process::id()
}

/// ShowWindow for another app's window, without waiting for it: an app may
/// take a good part of a second to restore or minimize a window, and the bar
/// would stand still meanwhile. The request is in the window's queue when this
/// returns, so whatever is asked of the window next comes after it. When
/// Windows refuses, posts the matching WM_SYSCOMMAND instead: windows of apps
/// running as admin reject ShowWindow from Beckon (UIPI, "access denied"), but
/// take the same system command Explorer's taskbar posts to them.
pub fn show_cmd(hwnd: HWND, cmd: SHOW_WINDOW_CMD) {
    use windows::Win32::Foundation::{
        GetLastError, SetLastError, ERROR_ACCESS_DENIED, WIN32_ERROR,
    };
    unsafe {
        if is_own(hwnd) {
            let _ = ShowWindow(hwnd, cmd);
            return;
        }
        SetLastError(WIN32_ERROR(0));
        let _ = ShowWindowAsync(hwnd, cmd);
        let err = GetLastError();
        if err != ERROR_ACCESS_DENIED {
            return;
        }
        let sc = match cmd {
            SW_RESTORE => SC_RESTORE,
            SW_MINIMIZE => SC_MINIMIZE,
            SW_MAXIMIZE => SC_MAXIMIZE,
            _ => return,
        };
        let posted = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
        tracing::info!(
            hwnd = hwnd.0 as isize,
            cmd = cmd.0,
            posted = posted.is_ok(),
            "ShowWindow refused (admin window?); posted the system command instead"
        );
    }
}

/// Like clicking the window's X. Windows of apps running as admin refuse
/// WM_CLOSE from Beckon, but take the system command (see `show_cmd`).
pub fn close(hwnd: HWND) {
    let post = |msg: u32, wp: u32| unsafe {
        PostMessageW(Some(hwnd), msg, WPARAM(wp as usize), LPARAM(0))
    };
    if let Err(e) = post(WM_CLOSE, 0).or_else(|_| post(WM_SYSCOMMAND, SC_CLOSE)) {
        tracing::info!(hwnd = hwnd.0 as isize, "close refused ({e})");
    }
}

/// Moves a window to the next monitor (left to right, wrapping), keeping its
/// relative position and maximized state.
pub fn move_to_next_monitor(hwnd: HWND) {
    let mons = crate::monitors::all();
    if mons.len() < 2 {
        return;
    }
    let current = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let idx = mons.iter().position(|m| m.handle == current).unwrap_or(0);
    move_to_monitor(hwnd, mons[(idx + 1) % mons.len()].handle);
}

/// Where a window at `r` on monitor `from` goes on monitor `to`: the same
/// relative place, and the size it has at that monitor's scale, all on screen.
fn moved_rect(r: &RECT, from: &crate::monitors::Monitor, to: &crate::monitors::Monitor) -> RECT {
    let (f, t) = (&from.work, &to.work);
    let (tw, th) = (t.right - t.left, t.bottom - t.top);
    let k = to.dpi as f32 / from.dpi as f32;
    let size = |len: i32, max: i32| ((len as f32 * k).round() as i32).min(max);
    let (w, h) = (size(r.right - r.left, tw), size(r.bottom - r.top, th));
    let rx = (r.left - f.left) as f32 / (f.right - f.left) as f32;
    let ry = (r.top - f.top) as f32 / (f.bottom - f.top) as f32;
    let x = t.left + (rx * tw as f32) as i32;
    let y = t.top + (ry * th as f32) as i32;
    // Windows' invisible borders reach a little over the edge of the screen.
    let over = |past: i32| past.clamp(0, 16);
    let x = util::keep_inside(
        x,
        w,
        t.left - over(f.left - r.left),
        t.right + over(r.right - f.right),
        0,
    );
    let y = util::keep_inside(y, h, t.top, t.bottom + over(r.bottom - f.bottom), 0);
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// Moves `hwnd` to monitor `to`, keeping its relative place and size (a
/// maximized window stays maximized).
pub fn move_to_monitor(hwnd: HWND, to: windows::Win32::Graphics::Gdi::HMONITOR) {
    let mons = crate::monitors::all();
    let current = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let (Some(from), Some(to)) = (
        mons.iter().find(|m| m.handle == current),
        mons.iter().find(|m| m.handle == to),
    ) else {
        return;
    };
    if from.handle == to.handle {
        return;
    }
    let place = |r: &RECT| moved_rect(r, from, to);
    let busy = !responsive(hwnd);
    if busy && unsafe { IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() } {
        // Moving these reads the window's size between steps, which a busy
        // app cannot answer; it would only freeze Beckon.
        tracing::info!(hwnd = hwnd.0 as isize, "window not answering; not moved");
        return;
    }
    unsafe {
        // A minimized window sits off-screen: move where it restores to.
        if IsIconic(hwnd).as_bool() {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp).is_err() {
                return;
            }
            // rcNormalPosition is in workspace coordinates: offset by the
            // primary monitor's work area (not for tool windows).
            let tool = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
            let (ox, oy) = mons
                .iter()
                .find(|m| m.rect.left == 0 && m.rect.top == 0)
                .filter(|_| !tool)
                .map_or((0, 0), |m| {
                    (m.work.left - m.rect.left, m.work.top - m.rect.top)
                });
            let n = wp.rcNormalPosition;
            let screen = RECT {
                left: n.left + ox,
                top: n.top + oy,
                right: n.right + ox,
                bottom: n.bottom + oy,
            };
            // The size stays: arriving at another scale when it is restored,
            // the app sizes itself, and scaling it here too would do it twice.
            let same_scale = crate::monitors::Monitor {
                dpi: to.dpi,
                ..from.clone()
            };
            let r = moved_rect(&screen, &same_scale, to);
            wp.rcNormalPosition = RECT {
                left: r.left - ox,
                top: r.top - oy,
                right: r.right - ox,
                bottom: r.bottom - oy,
            };
            wp.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
            let _ = SetWindowPlacement(hwnd, &wp);
            return;
        }
        let maximized = IsZoomed(hwnd).as_bool();
        if maximized {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return;
        }
        let n = place(&r);
        let flags = if busy {
            // Moved when the app answers again.
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
        } else {
            SWP_NOZORDER | SWP_NOACTIVATE
        };
        // Twice between scales: arriving, the app sizes itself anew.
        for _ in 0..if from.dpi == to.dpi { 1 } else { 2 } {
            let (w, h) = (n.right - n.left, n.bottom - n.top);
            let _ = SetWindowPos(hwnd, None, n.left, n.top, w, h, flags);
        }
        if maximized {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

/// Whether the window stays above others.
pub fn is_topmost(hwnd: HWND) -> bool {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
}

/// Turns "always on top" on or off for a window.
pub fn set_topmost(hwnd: HWND, on: bool) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(if on { HWND_TOPMOST } else { HWND_NOTOPMOST }),
            0,
            0,
            0,
            0,
            // Queued, so a hung app cannot hold Beckon up.
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

thread_local! {
    /// Windows Beckon made see-through, so it can undo only its own change.
    static FADED: std::cell::RefCell<std::collections::HashSet<isize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Whether a window's see-through level can be changed: Store apps and
/// windows that draw their own transparency (UpdateLayeredWindow) can't.
pub fn can_set_opacity(hwnd: HWND) -> bool {
    let class = crate::util::class_name(hwnd);
    if class == "ApplicationFrameWindow" || class == "Windows.UI.Core.CoreWindow" {
        return false;
    }
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED.0 == 0 {
            return true;
        }
        // Layered already: only if it uses attributes (ours or its own alpha).
        let mut key = windows::Win32::Foundation::COLORREF(0);
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags)).is_ok()
            && (FADED.with(|f| f.borrow().contains(&(hwnd.0 as isize)))
                || flags.0 & LWA_COLORKEY.0 == 0)
    }
}

/// The window's opacity in percent (100 when it isn't see-through).
pub fn opacity(hwnd: HWND) -> u8 {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED.0 == 0 {
            return 100;
        }
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_err()
            || flags.0 & LWA_ALPHA.0 == 0
        {
            return 100;
        }
        ((alpha as u32 * 100 + 127) / 255) as u8
    }
}

/// Sets a window's opacity in percent; 100 undoes Beckon's change.
pub fn set_opacity(hwnd: HWND, percent: u8) {
    let key = hwnd.0 as isize;
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if percent >= 100 {
            let ours = FADED.with(|f| f.borrow_mut().remove(&key));
            if ours {
                let _ = SetLayeredWindowAttributes(
                    hwnd,
                    windows::Win32::Foundation::COLORREF(0),
                    255,
                    LWA_ALPHA,
                );
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED.0 as isize));
            } else if ex as u32 & WS_EX_LAYERED.0 != 0 {
                let _ = SetLayeredWindowAttributes(
                    hwnd,
                    windows::Win32::Foundation::COLORREF(0),
                    255,
                    LWA_ALPHA,
                );
            }
            return;
        }
        if ex as u32 & WS_EX_LAYERED.0 == 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
            FADED.with(|f| f.borrow_mut().insert(key));
        }
        let alpha = (percent as u32 * 255 / 100) as u8;
        let _ = SetLayeredWindowAttributes(
            hwnd,
            windows::Win32::Foundation::COLORREF(0),
            alpha,
            LWA_ALPHA,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::Monitor;

    fn monitor(left: i32, w: i32, h: i32, dpi: u32) -> Monitor {
        let r = rect(left, 0, w, h);
        Monitor {
            handle: HMONITOR::default(),
            number: 1,
            rect: r,
            work: r,
            dpi,
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    #[test]
    fn a_moved_window_stays_on_screen() {
        let wide = monitor(0, 3440, 1440, 96);
        let small = monitor(3440, 1920, 1080, 96);
        // The right half of the wide one.
        let r = moved_rect(&rect(1720, 0, 1720, 1440), &wide, &small);
        assert_eq!(r, rect(3440 + 200, 0, 1720, 1080));
        // Same place on an equal monitor, invisible borders included.
        let twin = monitor(3440, 3440, 1440, 96);
        let r = moved_rect(&rect(1713, 0, 1734, 1447), &wide, &twin);
        assert_eq!((r.left, r.right), (3440 + 1713, 3440 + 3447));
        // Bigger scale, bigger window.
        let sharp = monitor(3440, 3840, 2160, 144);
        let r = moved_rect(&rect(0, 0, 800, 600), &wide, &sharp);
        assert_eq!(r, rect(3440, 0, 1200, 900));
    }
}
