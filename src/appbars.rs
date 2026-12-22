//! The app-bar server, used while Beckon is the shell.
//!
//! Normally Explorer answers SHAppBarMessage: it hands out screen edges to app
//! bars, shrinks the work area so maximized windows leave room for them, tells
//! them when a full-screen app opens, and reports where the taskbar is. With
//! Explorer gone those calls reach Beckon's tray window (class Shell_TrayWnd),
//! and Beckon's own bars call in here directly.

use std::cell::{Cell, RefCell};

use windows::Win32::Foundation::{HANDLE, LPARAM, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Shell::{SHLockShared, SHUnlockShared, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::*;

const ABM_NEW: u32 = 0;
const ABM_REMOVE: u32 = 1;
const ABM_QUERYPOS: u32 = 2;
const ABM_SETPOS: u32 = 3;
const ABM_GETSTATE: u32 = 4;
const ABM_GETTASKBARPOS: u32 = 5;
const ABM_SETSTATE: u32 = 10;

const ABN_POSCHANGED: usize = 1;
const ABN_FULLSCREENAPP: usize = 2;

const ABE_LEFT: u32 = 0;
const ABE_TOP: u32 = 1;
const ABE_RIGHT: u32 = 2;
const ABE_BOTTOM: u32 = 3;

const ABS_ALWAYSONTOP: usize = 2;

/// APPBARDATA as shell32 sends it between processes: handles are 32 bits.
#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarData3264 {
    cb_size: u32,
    hwnd: u32,
    callback: u32,
    edge: u32,
    rc: RECT,
    lparam: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AppBarMsg3264 {
    abd: AppBarData3264,
    message: u32,
    shared: u32,
    pid: u32,
    _align: u32,
}

#[derive(Clone, Copy)]
struct Bar {
    hwnd: isize,
    callback: u32,
    edge: u32,
    /// The space it reserves; empty until ABM_SETPOS.
    rect: RECT,
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
    static FULLSCREEN: Cell<bool> = const { Cell::new(false) };
}

fn empty(r: &RECT) -> bool {
    r.right <= r.left || r.bottom <= r.top
}

fn alive(h: isize) -> bool {
    unsafe { IsWindow(Some(crate::util::isize_to_hwnd(h))).as_bool() }
}

fn notify(bar: &Bar, code: usize, l: isize) {
    if bar.callback != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(crate::util::isize_to_hwnd(bar.hwnd)),
                bar.callback,
                WPARAM(code),
                LPARAM(l),
            );
        }
    }
}

/// Moves `rc` off the space other bars on the same edge of the same monitor
/// already hold, where they overlap it. A bar on a monitor above or beside is
/// no reason to move: pushing it would push back, without end.
fn adjust(bars: &[Bar], me: isize, edge: u32, rc: &mut RECT) {
    use windows::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONEAREST};
    let monitor = unsafe { MonitorFromRect(rc, MONITOR_DEFAULTTONEAREST) };
    let held: Vec<RECT> = bars
        .iter()
        .filter(|b| {
            b.hwnd != me
                && b.edge == edge
                && !empty(&b.rect)
                && unsafe { MonitorFromRect(&b.rect, MONITOR_DEFAULTTONEAREST) } == monitor
        })
        .map(|b| b.rect)
        .collect();
    push_clear(&held, edge, rc);
}

/// Pushes `rc` away from `edge` until it overlaps none of `held`. Moving off
/// one can put it on another, so they are gone through until nothing moves;
/// each push goes the same way, past one of them, so that ends.
fn push_clear(held: &[RECT], edge: u32, rc: &mut RECT) {
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    for _ in 0..=held.len() {
        let hit = held.iter().find(|b| {
            b.left < rc.right && b.right > rc.left && b.top < rc.bottom && b.bottom > rc.top
        });
        let Some(b) = hit else { return };
        match edge {
            ABE_TOP => (rc.top, rc.bottom) = (b.bottom, b.bottom + h),
            ABE_BOTTOM => (rc.top, rc.bottom) = (b.top - h, b.top),
            ABE_LEFT => (rc.left, rc.right) = (b.right, b.right + w),
            ABE_RIGHT => (rc.left, rc.right) = (b.left - w, b.left),
            _ => return,
        }
    }
}

/// Sets every monitor's work area to its full size minus the space bars reserve.
pub fn update_work_area() {
    let bars = BARS.with(|b| b.borrow().clone());
    for m in crate::monitors::all() {
        let mut work = m.rect;
        for b in bars.iter().filter(|b| !empty(&b.rect)) {
            let cx = (b.rect.left + b.rect.right) / 2;
            let cy = (b.rect.top + b.rect.bottom) / 2;
            if cx < m.rect.left || cx >= m.rect.right || cy < m.rect.top || cy >= m.rect.bottom {
                continue;
            }
            match b.edge {
                ABE_TOP => work.top = work.top.max(b.rect.bottom),
                ABE_BOTTOM => work.bottom = work.bottom.min(b.rect.top),
                ABE_LEFT => work.left = work.left.max(b.rect.right),
                ABE_RIGHT => work.right = work.right.min(b.rect.left),
                _ => {}
            }
        }
        if work != m.work {
            tracing::info!(?work, monitor = m.number, "work area set");
            unsafe {
                let _ = SystemParametersInfoW(
                    SPI_SETWORKAREA,
                    0,
                    Some(&mut work as *mut RECT as *mut _),
                    SPIF_SENDCHANGE,
                );
            }
        }
    }
}

/// Message to Beckon's main window: run `update_work_area`.
pub const WM_BECKON_WORK_AREA: u32 = WM_APP + 61;

/// Updates the work area from the main message loop, not inside an app-bar
/// call: the change is broadcast to every window, Beckon's bars included.
fn update_work_area_soon() {
    unsafe {
        let _ = PostMessageW(
            Some(crate::app::main_hwnd()),
            WM_BECKON_WORK_AREA,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Answers one app-bar message. `abd` is read and, where the message returns a
/// rectangle, written back.
pub fn handle(msg: u32, abd: &mut APPBARDATA) -> usize {
    let me = crate::util::hwnd_to_isize(abd.hWnd);
    let dropped = BARS.with(|b| {
        let mut bars = b.borrow_mut();
        let n = bars.len();
        bars.retain(|b| alive(b.hwnd));
        n != bars.len()
    });
    if dropped {
        // An app closed without removing its bar: give its space back.
        update_work_area_soon();
    }
    match msg {
        ABM_NEW => BARS.with(|b| {
            let mut bars = b.borrow_mut();
            if me == 0 || bars.iter().any(|b| b.hwnd == me) {
                return 0;
            }
            bars.push(Bar {
                hwnd: me,
                callback: abd.uCallbackMessage,
                edge: abd.uEdge,
                rect: RECT::default(),
            });
            1
        }),
        ABM_REMOVE => {
            let removed = BARS.with(|b| {
                let mut bars = b.borrow_mut();
                let n = bars.len();
                bars.retain(|b| b.hwnd != me);
                n != bars.len()
            });
            if removed {
                update_work_area_soon();
                BARS.with(|b| b.borrow().iter().for_each(|b| notify(b, ABN_POSCHANGED, 0)));
            }
            removed as usize
        }
        ABM_QUERYPOS => {
            BARS.with(|b| adjust(&b.borrow(), me, abd.uEdge, &mut abd.rc));
            1
        }
        ABM_SETPOS => {
            let known = BARS.with(|b| {
                let mut bars = b.borrow_mut();
                let snapshot = bars.clone();
                adjust(&snapshot, me, abd.uEdge, &mut abd.rc);
                match bars.iter_mut().find(|b| b.hwnd == me) {
                    Some(bar) => {
                        let changed = bar.rect != abd.rc || bar.edge != abd.uEdge;
                        bar.rect = abd.rc;
                        bar.edge = abd.uEdge;
                        Some(changed)
                    }
                    None => None,
                }
            });
            match known {
                Some(true) => {
                    update_work_area_soon();
                    BARS.with(|b| {
                        b.borrow()
                            .iter()
                            .filter(|b| b.hwnd != me)
                            .for_each(|b| notify(b, ABN_POSCHANGED, 0))
                    });
                    1
                }
                Some(false) => 1,
                None => 0,
            }
        }
        ABM_GETSTATE => {
            // Docked bars are always on top; floating ones reserve nothing and
            // are best reported as neither, so maximized windows leave no gap.
            let docked = BARS.with(|b| b.borrow().iter().any(|b| !empty(&b.rect)));
            if docked {
                ABS_ALWAYSONTOP
            } else {
                0
            }
        }
        ABM_GETTASKBARPOS => match taskbar_rect() {
            Some((rc, edge)) => {
                abd.rc = rc;
                abd.uEdge = edge;
                1
            }
            None => 0,
        },
        ABM_SETSTATE => 1,
        // ABM_ACTIVATE, ABM_WINDOWPOSCHANGED: nothing to do. Auto-hide bars of
        // other apps (ABM_SETAUTOHIDEBAR[EX]) are refused; none are reported.
        6 | 9 => 1,
        _ => 0,
    }
}

/// Where "the taskbar" is: Beckon's bar on the primary monitor, else any of its bars.
fn taskbar_rect() -> Option<(RECT, u32)> {
    let pid = std::process::id();
    let bars = BARS.with(|b| b.borrow().clone());
    let ours: Vec<Bar> = bars
        .into_iter()
        .filter(|b| {
            let mut p = 0u32;
            unsafe { GetWindowThreadProcessId(crate::util::isize_to_hwnd(b.hwnd), Some(&mut p)) };
            p == pid
        })
        .collect();
    let rect_of = |b: &Bar| {
        if !empty(&b.rect) {
            return b.rect;
        }
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(crate::util::isize_to_hwnd(b.hwnd), &mut r);
        }
        r
    };
    let on_primary = |r: &RECT| unsafe {
        use windows::Win32::Graphics::Gdi::*;
        let m = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(m, &mut mi).as_bool() && mi.dwFlags & MONITORINFOF_PRIMARY != 0
    };
    let pick = ours
        .iter()
        .find(|b| on_primary(&rect_of(b)))
        .or_else(|| ours.first())?;
    let edge = if pick.edge <= ABE_BOTTOM {
        pick.edge
    } else {
        ABE_BOTTOM
    };
    Some((rect_of(pick), edge))
}

/// Answers an app-bar message another app sent to the tray window
/// (WM_COPYDATA, dwData 0). Results that carry a rectangle go back through
/// the caller's shared memory, as Explorer does it.
pub fn on_copydata(cds: &COPYDATASTRUCT) -> isize {
    if (cds.cbData as usize) < std::mem::size_of::<AppBarMsg3264>() || cds.lpData.is_null() {
        return 0;
    }
    let m: AppBarMsg3264 = unsafe { std::ptr::read_unaligned(cds.lpData as *const AppBarMsg3264) };
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: crate::util::isize_to_hwnd(m.abd.hwnd as i32 as isize),
        uCallbackMessage: m.abd.callback,
        uEdge: m.abd.edge,
        rc: m.abd.rc,
        lParam: LPARAM(m.abd.lparam as isize),
    };
    let r = handle(m.message, &mut abd);
    if matches!(m.message, ABM_QUERYPOS | ABM_SETPOS | ABM_GETTASKBARPOS) && m.shared != 0 {
        unsafe {
            let p = SHLockShared(HANDLE(m.shared as usize as *mut _), m.pid) as *mut AppBarData3264;
            if !p.is_null() && !view_holds::<AppBarData3264>(p as *const _) {
                // The caller's block is too small for the answer: don't write past it.
                let _ = SHUnlockShared(p as *const _);
            } else if !p.is_null() {
                let mut out = std::ptr::read_unaligned(p);
                out.rc = abd.rc;
                out.edge = abd.uEdge;
                std::ptr::write_unaligned(p, out);
                let _ = SHUnlockShared(p as *const _);
            }
        }
    }
    r as isize
}

/// Whether the mapped view at `p` has room for a `T` (the caller chose its size).
fn view_holds<T>(p: *const std::ffi::c_void) -> bool {
    use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION};
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let n = unsafe {
        VirtualQuery(
            Some(p),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if n == 0 {
        return false;
    }
    let start = mbi.BaseAddress as usize;
    let end = start.saturating_add(mbi.RegionSize);
    (p as usize).saturating_add(std::mem::size_of::<T>()) <= end
}

/// Called about once a second: tells app bars when a full-screen app opens or closes.
pub fn tick() {
    let now = crate::gamemode::fullscreen_now();
    if FULLSCREEN.with(|f| f.replace(now)) != now {
        BARS.with(|b| {
            b.borrow()
                .iter()
                .for_each(|b| notify(b, ABN_FULLSCREENAPP, now as isize))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_bar_clears_every_other_one() {
        let bar = |top, bottom| RECT {
            left: 0,
            top,
            right: 100,
            bottom,
        };
        // Pushed off the second one listed, it would land on the first.
        let mut rc = bar(0, 30);
        push_clear(&[bar(40, 70), bar(0, 40)], ABE_TOP, &mut rc);
        assert_eq!(rc, bar(70, 100));
        let mut rc = bar(970, 1000);
        push_clear(&[bar(930, 960), bar(960, 1000)], ABE_BOTTOM, &mut rc);
        assert_eq!(rc, bar(900, 930));
        // Free already: it stays.
        let mut rc = bar(70, 90);
        push_clear(&[bar(40, 70), bar(0, 40)], ABE_TOP, &mut rc);
        assert_eq!(rc, bar(70, 90));
    }
}
