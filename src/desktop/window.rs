//! The desktop process: one window behind all others, over every monitor.

use std::cell::{Cell, RefCell};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateSolidBrush, DeleteDC, DeleteObject, EndPaint,
    FillRect, InvalidateRect, SelectObject, HDC, PAINTSTRUCT, RDW_ALLCHILDREN, RDW_ERASE,
    RDW_INVALIDATE, SRCCOPY,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegNotifyChangeKeyValue, HKEY, HKEY_CURRENT_USER, KEY_NOTIFY,
    REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_THREAD_AGNOSTIC, REG_OPTION_NON_VOLATILE,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, SetProcessWorkingSetSize, TerminateProcess,
    WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::wallpaper::{self, Picture, Plan};
use super::{icons, CLASS, WM_DESKTOP_RELOAD};
use crate::config::{Config, DesktopCfg};
use crate::util;

/// The wallpaper, a monitor or the work area changed: look again once things settle.
const TIMER_REFRESH: usize = 1;
const REFRESH_MS: u32 = 400;
/// Hands back the memory that loading pictures touched.
const TIMER_TRIM: usize = 2;
const TRIM_MS: u32 = 5_000;

struct Desktop {
    cfg: DesktopCfg,
    /// Every monitor's plan, with its picture unless it is a plain color.
    shown: Vec<(Plan, Option<Picture>)>,
}

thread_local! {
    static DESKTOP: RefCell<Option<Desktop>> = const { RefCell::new(None) };
}

/// `beckon --desktop <pid>`: shows the desktop until both switches are off or
/// the Beckon with that pid is gone.
pub fn run(beckon: u32) -> Result<(), String> {
    end_with(beckon)?;
    unsafe {
        // COM with drag and drop, for the icons.
        let _ = windows::Win32::System::Ole::OleInitialize(None);
    }
    crate::theme::apply_menu_mode();
    let window = create().map_err(|e| format!("no desktop window: {e}"))?;
    // Read only now that the window can be told about changes, so none is missed.
    if !reload(window) {
        return Ok(());
    }
    unsafe {
        let _ = ShowWindow(window, SW_SHOWNA);
    }
    fit(window);
    tracing::info!("desktop shown");

    watch_front(window);

    // Settings write the wallpaper here; not every change is broadcast.
    let wallpaper = KeyWatch::new(w!(r"Control Panel\Desktop"));
    loop {
        let mut handles: Vec<HANDLE> = wallpaper.iter().map(|k| k.event).collect();
        handles.extend(icons::watched());
        let r = unsafe {
            MsgWaitForMultipleObjectsEx(
                (!handles.is_empty()).then_some(&handles),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        let signalled = r.0.checked_sub(WAIT_OBJECT_0.0);
        if let Some(&h) = signalled.and_then(|n| handles.get(n as usize)) {
            if let Some(k) = wallpaper.as_ref().filter(|k| k.event == h) {
                k.arm();
                refresh_soon(window);
            } else {
                icons::changed(window, h);
            }
            continue;
        }
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                if !icons::key(&msg) {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                // By now a drag or a menu that it started is over too.
                if matches!(
                    msg.message,
                    WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_KEYDOWN | WM_MOUSEWHEEL
                ) {
                    icons::used(window);
                }
            }
        }
    }
}

/// Ends this process when Beckon does. On its own thread, so that a menu
/// add-on that hangs the window can't leave a dead desktop behind.
fn end_with(beckon: u32) -> Result<(), String> {
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, beckon) }
        .map_err(|e| format!("cannot watch Beckon ({beckon}): {e}"))?;
    let raw = process.0 as isize;
    std::thread::Builder::new()
        .name("beckon-gone".into())
        .spawn(move || unsafe {
            WaitForSingleObject(HANDLE(raw as *mut _), INFINITE);
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        })
        .map(|_| ())
        .map_err(|e| format!("cannot watch Beckon: {e}"))
}

/// An event that fires when a value under a key of the current user changes.
pub struct KeyWatch {
    key: HKEY,
    pub event: HANDLE,
}

impl KeyWatch {
    /// The key is made if it isn't there yet: Windows writes some only once
    /// their setting is changed.
    pub fn new(path: PCWSTR) -> Option<KeyWatch> {
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path,
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_NOTIFY,
                None,
                &mut key,
                None,
            )
            .ok()
            .ok()?;
            let Ok(event) = CreateEventW(None, false, false, None) else {
                let _ = RegCloseKey(key);
                return None;
            };
            let k = KeyWatch { key, event };
            k.arm();
            Some(k)
        }
    }

    pub fn arm(&self) {
        unsafe {
            let _ = RegNotifyChangeKeyValue(
                self.key,
                false,
                REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_THREAD_AGNOSTIC,
                Some(self.event),
                true,
            );
        }
    }
}

impl Drop for KeyWatch {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.key);
            let _ = CloseHandle(self.event);
        }
    }
}

fn create() -> windows::core::Result<HWND> {
    let class = unsafe { CLASS.to_string() }.unwrap_or_default();
    util::register_class(&class, Some(proc_), CS_DBLCLKS)?;
    let r = crate::shell::virtual_screen();
    unsafe {
        let window = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            PCWSTR::null(), // no title: not an app's window
            WS_POPUP | WS_CLIPCHILDREN,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            None,
            None,
        )?;
        // Screen-sized, but not a full-screen app (documented for the
        // taskbar's own check, see ITaskbarList2::MarkFullscreenWindow).
        let _ = SetPropW(
            window,
            w!("NonRudeHWND"),
            Some(HANDLE(std::ptr::without_provenance_mut(1))),
        );
        Ok(window)
    }
}

/// Over all monitors, behind every window.
fn fit(window: HWND) {
    let r = crate::shell::virtual_screen();
    unsafe {
        let _ = SetWindowPos(
            window,
            Some(HWND_BOTTOM),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOACTIVATE,
        );
    }
}

thread_local! {
    /// The desktop window (an HWND), for the hooks.
    static WINDOW: Cell<isize> = const { Cell::new(0) };
    /// Tells about windows that appear. Only there while the desktop is in front.
    static APPEARING: Cell<Option<HWINEVENTHOOK>> = const { Cell::new(None) };
}

/// Keeps windows that open while the desktop is in front above it. Windows puts
/// one that may not take the focus right behind the window that has it, which
/// here would be behind the desktop.
fn watch_front(window: HWND) {
    WINDOW.set(util::hwnd_to_isize(window));
    hook(EVENT_SYSTEM_FOREGROUND);
    front_changed(unsafe { GetForegroundWindow() });
}

fn hook(event: u32) -> Option<HWINEVENTHOOK> {
    let h = unsafe {
        SetWinEventHook(
            event,
            event,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if h.is_invalid() {
        tracing::warn!(
            event,
            "no window events; windows may open behind the desktop"
        );
        return None;
    }
    Some(h)
}

fn front_changed(front: HWND) {
    let desktop = util::isize_to_hwnd(WINDOW.get());
    let ours = !front.is_invalid() && (front == desktop || front == unsafe { GetShellWindow() });
    match (ours, APPEARING.get()) {
        (true, None) => {
            APPEARING.set(hook(EVENT_OBJECT_SHOW));
            sink(desktop); // one may have come before the hook
        }
        (false, Some(h)) => {
            APPEARING.set(None);
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    if event == EVENT_SYSTEM_FOREGROUND {
        front_changed(window);
    } else if GetAncestor(window, GA_ROOT) == window {
        sink(util::isize_to_hwnd(WINDOW.get()));
    }
}

/// Puts the desktop below everything again if a window is behind it.
fn sink(desktop: HWND) {
    unsafe {
        let shell = GetShellWindow();
        let mut next = GetWindow(desktop, GW_HWNDNEXT);
        while let Ok(w) = next {
            if w != shell && IsWindowVisible(w).as_bool() {
                // `stay_behind` finds the place.
                let _ = SetWindowPos(
                    desktop,
                    Some(HWND_BOTTOM),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                return;
            }
            next = GetWindow(w, GW_HWNDNEXT);
        }
    }
}

/// Reads the settings and shows them. False when nothing is to be shown.
fn reload(window: HWND) -> bool {
    let cfg = match Config::load() {
        Ok(c) => c.desktop,
        Err(e) => {
            tracing::warn!("config not read: {e}");
            // Keep what is there; at the start there is nothing to keep.
            return DESKTOP.with(|d| d.borrow().is_some());
        }
    };
    if !cfg.any() {
        tracing::info!("the desktop is off; closing");
        return false;
    }
    DESKTOP.with(|d| {
        let mut d = d.borrow_mut();
        let d = d.get_or_insert_with(|| Desktop {
            cfg: cfg.clone(),
            shown: Vec::new(),
        });
        d.cfg = cfg.clone();
    });
    refresh(window);
    icons::set(window, cfg.icons);
    true
}

fn refresh_soon(window: HWND) {
    unsafe {
        SetTimer(Some(window), TIMER_REFRESH, REFRESH_MS, None);
    }
}

/// Brings the pictures up to date. Costs next to nothing when none changed.
fn refresh(window: HWND) {
    let Some(cfg) = DESKTOP.with(|d| d.borrow().as_ref().map(|d| d.cfg.clone())) else {
        return;
    };
    let plans = if cfg.wallpaper {
        wallpaper::plans(crate::shell::virtual_screen(), &cfg.pictures)
    } else {
        Vec::new()
    };
    let same = DESKTOP.with(|d| {
        d.borrow()
            .as_ref()
            .is_some_and(|d| d.shown.iter().map(|(p, _)| p).eq(plans.iter()))
    });
    if same {
        return;
    }
    let shown: Vec<_> = plans
        .into_iter()
        .map(|p| {
            let picture = wallpaper::render(&p).unwrap_or_else(|e| {
                tracing::error!(file = ?p.file, "wallpaper not drawn: {e}");
                None
            });
            (p, picture)
        })
        .collect();
    tracing::info!(
        monitors = shown.len(),
        pictures = shown.iter().filter(|(_, p)| p.is_some()).count(),
        "wallpaper loaded"
    );
    DESKTOP.with(|d| {
        if let Some(d) = d.borrow_mut().as_mut() {
            d.shown = shown;
        }
    });
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::RedrawWindow(
            Some(window),
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
        SetTimer(Some(window), TIMER_TRIM, TRIM_MS, None);
    }
}

fn fill(dc: HDC, r: &RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(dc, r, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// Draws the whole background; the DC is clipped to what is needed.
pub fn paint(window: HWND, dc: HDC) {
    let all = crate::shell::virtual_screen();
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(window, &mut client);
    }
    DESKTOP.with(|d| {
        let d = d.borrow();
        let shown = d.as_ref().map(|d| d.shown.as_slice()).unwrap_or_default();
        if shown.is_empty() {
            fill(dc, &client, 0);
            return;
        }
        for (plan, picture) in shown {
            let m = plan.monitor;
            let r = RECT {
                left: m.left - all.left,
                top: m.top - all.top,
                right: m.right - all.left,
                bottom: m.bottom - all.top,
            };
            let Some(picture) = picture else {
                fill(dc, &r, plan.color);
                continue;
            };
            unsafe {
                let mem = CreateCompatibleDC(Some(dc));
                let old = SelectObject(mem, picture.handle().into());
                let _ = BitBlt(
                    dc,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    Some(mem),
                    0,
                    0,
                    SRCCOPY,
                );
                SelectObject(mem, old);
                let _ = DeleteDC(mem);
            }
        }
    });
}

/// Keeps the window behind all others. The shell window (ShellAppRuntime's or
/// Beckon's black one) may be visible too: stay just in front of that.
unsafe fn stay_behind(window: HWND, pos: &mut WINDOWPOS) {
    pos.flags &= !SWP_NOZORDER;
    pos.hwndInsertAfter = HWND_BOTTOM;
    let shell = GetShellWindow();
    if shell.is_invalid() || shell == window || !IsWindowVisible(shell).as_bool() {
        return;
    }
    match GetWindow(shell, GW_HWNDPREV) {
        Ok(above) if above == window => pos.flags |= SWP_NOZORDER,
        Ok(above) => pos.hwndInsertAfter = above,
        Err(_) => {}
    }
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGING => {
            stay_behind(h, &mut *(l.0 as *mut WINDOWPOS));
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            paint(h, HDC(w.0 as *mut _));
            LRESULT(1)
        }
        WM_PAINT => {
            // Everything is drawn as background, which this asks for.
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(h, &mut ps);
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            fit(h);
            let _ = InvalidateRect(Some(h), None, true);
            refresh_soon(h);
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
            crate::theme::apply_menu_mode();
            icons::forward(msg, w, l);
            refresh_soon(h);
            LRESULT(0)
        }
        WM_TIMER if w.0 == TIMER_REFRESH => {
            let _ = KillTimer(Some(h), TIMER_REFRESH);
            refresh(h);
            icons::refit(h);
            LRESULT(0)
        }
        WM_TIMER if w.0 == TIMER_TRIM => {
            let _ = KillTimer(Some(h), TIMER_TRIM);
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
            LRESULT(0)
        }
        WM_TIMER if w.0 == icons::TIMER_PLACE => {
            icons::place(h);
            LRESULT(0)
        }
        WM_TIMER if w.0 == icons::TIMER_SYNC => {
            icons::sync(h);
            LRESULT(0)
        }
        WM_TIMER if w.0 == icons::TIMER_SAVE => {
            let _ = KillTimer(Some(h), icons::TIMER_SAVE);
            icons::save();
            LRESULT(0)
        }
        WM_SETFOCUS => {
            icons::focus();
            LRESULT(0)
        }
        WM_DESKTOP_RELOAD => {
            if !reload(h) {
                icons::close(h);
                let _ = ShowWindow(h, SW_HIDE);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // Alt+F4 on the desktop does nothing.
        WM_CLOSE => LRESULT(0),
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, w, l),
    }
}
