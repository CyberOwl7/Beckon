//! The desktop process: one window behind all others, over every monitor.

use std::cell::RefCell;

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
    RegCloseKey, RegNotifyChangeKeyValue, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_NOTIFY,
    REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_THREAD_AGNOSTIC,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, SetProcessWorkingSetSize, TerminateProcess,
    WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};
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

    // Settings write the wallpaper here; not every change is broadcast.
    let watch = KeyWatch::new(w!(r"Control Panel\Desktop"));
    loop {
        let handles: &[HANDLE] = watch
            .as_ref()
            .map_or(&[], |k| std::slice::from_ref(&k.event));
        let r = unsafe {
            MsgWaitForMultipleObjectsEx(
                (!handles.is_empty()).then_some(handles),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if r == WAIT_OBJECT_0 && !handles.is_empty() {
            if let Some(k) = &watch {
                k.arm();
            }
            refresh_soon(window);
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
struct KeyWatch {
    key: HKEY,
    event: HANDLE,
}

impl KeyWatch {
    fn new(path: PCWSTR) -> Option<KeyWatch> {
        unsafe {
            let mut key = HKEY::default();
            RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_NOTIFY, &mut key)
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

    fn arm(&self) {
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
    let Some(on) = DESKTOP.with(|d| d.borrow().as_ref().map(|d| d.cfg.wallpaper)) else {
        return;
    };
    let plans = if on {
        wallpaper::plans(crate::shell::virtual_screen())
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
