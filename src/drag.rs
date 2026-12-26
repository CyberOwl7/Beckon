//! What happens while the user drags a window: the zones come up when asked
//! for, a window leaving its zone gets its old size back, and one let go over
//! a zone goes there. The mouse hook says when a drag starts and ends.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::ZoneTrigger;
use crate::joint::Joint;
use crate::theme::Theme;
use crate::zoned::{self, Size};
use crate::{layout, monitors, mouse, overlay, util, winlist};

const TICK_MS: u32 = 15;
/// A window that moved less than this was only clicked.
const MOVED: i32 = 4;

#[derive(Clone, Copy)]
pub struct Options {
    pub theme: Theme,
    pub gap: u32,
    pub trigger: ZoneTrigger,
    /// Resizing a window in a zone resizes its neighbours along.
    pub together: bool,
}

struct Drag {
    hwnd: HWND,
    options: Options,
    /// The window (its outer rectangle) when the drag began.
    start: RECT,
    resizing: bool,
    /// Resizing: the neighbours that follow.
    joint: Option<Joint>,
    /// The size to give back: the window comes out of a zone.
    before: Option<Size>,
    /// It has that size again.
    restored: bool,
    /// The zones may come up without a right-click: it is an app's window,
    /// not a dialog or a palette.
    auto: bool,
    /// A right-click showed or hid the zones; that wins from then on.
    manual: Option<bool>,
    timer: usize,
}

thread_local! {
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
}

fn outer(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r
}

/// Whether pressing the button at `press` takes hold of the window's border.
/// Asked of the window itself, and for apps that run their own resizing, seen
/// from the pointer's shape.
fn takes_border(hwnd: HWND, press: POINT) -> bool {
    let at = (press.y as u32 & 0xFFFF) << 16 | (press.x as u32 & 0xFFFF);
    let mut hit = 0usize;
    unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(at as i32 as isize),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut hit),
        );
        if hit as u32 == HTCAPTION {
            return false;
        }
        if (HTLEFT..=HTBOTTOMRIGHT).contains(&(hit as u32)) || hit as u32 == HTGROWBOX {
            return true;
        }
        let mut c = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        GetCursorInfo(&mut c).is_ok()
            && [IDC_SIZEWE, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZENESW]
                .into_iter()
                .any(|id| LoadCursorW(None, id).is_ok_and(|s| s == c.hCursor))
    }
}

pub fn started(hwnd: HWND, press: POINT, options: Options) {
    stop();
    let before = zoned::size_before(hwnd);
    let resizing = takes_border(hwnd, press);
    mouse::set_resizing(resizing);
    let auto = !resizing
        && matches!(options.trigger, ZoneTrigger::Shift | ZoneTrigger::Always)
        && winlist::is_task_window(hwnd);
    let joint = (resizing && options.together)
        .then(|| Joint::start(hwnd))
        .flatten();
    let timer = if auto || joint.is_some() || (before.is_some() && !resizing) {
        start_timer()
    } else {
        0
    };
    DRAG.with(|d| {
        *d.borrow_mut() = Some(Drag {
            hwnd,
            options,
            start: outer(hwnd),
            resizing,
            joint,
            before,
            restored: false,
            auto,
            manual: None,
            timer,
        })
    });
}

fn start_timer() -> usize {
    unsafe { SetTimer(None, 0, TICK_MS, Some(on_tick)) }
}

/// Ends the drag's own things, and says what it was.
fn stop() -> Option<Drag> {
    let d = DRAG.with(|d| d.borrow_mut().take())?;
    if d.timer != 0 {
        unsafe {
            let _ = KillTimer(None, d.timer);
        }
    }
    Some(d)
}

/// Right click during a drag: show the zones, or hide them if they are showing.
pub fn toggle() {
    let ok = DRAG.with(|d| {
        let mut d = d.borrow_mut();
        let Some(d) = d.as_mut().filter(|d| !d.resizing) else {
            return false;
        };
        d.manual = Some(!overlay::drag_active());
        if d.timer == 0 {
            d.timer = start_timer();
        }
        true
    });
    if ok {
        tick();
    }
}

unsafe extern "system" fn on_tick(_: HWND, _: u32, id: usize, _: u32) {
    if DRAG.with(|d| d.borrow().as_ref().is_none_or(|d| d.timer != id)) {
        let _ = KillTimer(None, id);
        return;
    }
    tick();
}

fn moved(from: &RECT, to: &RECT) -> bool {
    (from.left - to.left).abs() >= MOVED || (from.top - to.top).abs() >= MOVED
}

/// Whether a window at `r` still is under the pointer once it is `w` by `h`.
fn stays_under(r: &RECT, w: i32, h: i32, p: POINT) -> bool {
    const EDGE: i32 = 40;
    p.x >= r.left && p.x < r.left + w - EDGE && p.y >= r.top && p.y < r.top + h
}

fn tick() {
    let p = util::pointer();
    let show = DRAG.with(|d| {
        let mut d = d.borrow_mut();
        let d = d.as_mut()?;
        if d.resizing {
            if let Some(j) = d.joint.as_mut() {
                j.follow(false);
            }
            return None;
        }
        let now = outer(d.hwnd);
        let has_moved = moved(&d.start, &now);
        if let Some(size) = d.before.filter(|_| has_moved && !d.restored) {
            // Windows keeps track of the drag from the window's corner, which
            // therefore can't move. Held too far right for the old size, the
            // window gets it when it is let go.
            let (w, h) = size.at(monitors::dpi_of_window(d.hwnd));
            if stays_under(&now, w, h, p) {
                d.restored = true;
                resize(d.hwnd, w, h);
            }
        }
        let auto = d.auto
            && has_moved
            && match d.options.trigger {
                ZoneTrigger::Always => true,
                ZoneTrigger::Shift => crate::winkey::key_held(VK_SHIFT),
                ZoneTrigger::Click | ZoneTrigger::Off => false,
            };
        Some((d.manual.unwrap_or(auto), d.options))
    });
    let Some((show, o)) = show else { return };
    match (show, overlay::drag_active()) {
        (true, true) => overlay::follow(p),
        (true, false) => overlay::show_drag(p, o.theme, o.gap),
        (false, true) => overlay::close(),
        (false, false) => {}
    }
}

fn resize(hwnd: HWND, w: i32, h: i32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            w,
            h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

/// Where a window at `r` goes when it becomes `w` by `h`: the pointer keeps
/// its share of the width to the left of it.
fn resized_under(r: &RECT, w: i32, h: i32, p: POINT) -> RECT {
    let share = (p.x - r.left) as f32 / (r.right - r.left).max(1) as f32;
    let left = if (0.0..=1.0).contains(&share) {
        p.x - (share * w as f32).round() as i32
    } else {
        r.left
    };
    RECT {
        left,
        top: r.top,
        right: left + w,
        bottom: r.top + h,
    }
}

fn same_size(a: &RECT, w: i32, h: i32) -> bool {
    (a.right - a.left - w).abs() <= 2 && (a.bottom - a.top - h).abs() <= 2
}

/// The button was let go at `p` (or Esc ended the drag).
pub fn ended(p: POINT) {
    let Some(mut d) = stop() else {
        if overlay::drag_active() {
            overlay::close();
        }
        return;
    };
    mouse::set_resizing(false);
    let cancelled = mouse::drag_cancelled();
    let mut target = None;
    if overlay::drag_active() {
        // The last look at the pointer was a moment ago.
        overlay::follow(p);
        target = overlay::drag_target();
        overlay::close();
    }
    if d.resizing {
        let mut all = vec![d.hwnd];
        if let Some(j) = d.joint.as_mut() {
            // After Esc too: the window is back, so they go back with it.
            j.follow(true);
            all.extend(j.windows());
        }
        if d.before.is_some() {
            zoned::resized(&all);
        }
        return;
    }
    if d.hwnd.is_invalid() {
        return;
    }
    if cancelled {
        if d.restored {
            layout::move_outer(d.hwnd, d.start);
        }
        return;
    }
    if let Some(r) = target {
        match d.before {
            Some(b) => zoned::place_from(d.hwnd, r, Some(b)),
            None => zoned::place(d.hwnd, r),
        }
        winlist::activate(d.hwnd);
        return;
    }
    let now = outer(d.hwnd);
    let Some(size) = d.before.filter(|_| moved(&d.start, &now)) else {
        return;
    };
    zoned::forget(d.hwnd);
    let (w, h) = size.at(monitors::dpi_of_window(d.hwnd));
    // Any other size is Windows' own doing: let go at the edge of the screen,
    // it maximized the window or gave it half.
    let as_dragged = same_size(
        &now,
        d.start.right - d.start.left,
        d.start.bottom - d.start.top,
    );
    if as_dragged && !same_size(&now, w, h) && !unsafe { IsZoomed(d.hwnd).as_bool() } {
        layout::move_outer(d.hwnd, resized_under(&now, w, h, p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZONE: RECT = RECT {
        left: 1000,
        top: 0,
        right: 2000,
        bottom: 1400,
    };

    #[test]
    fn the_old_size_comes_back_under_the_pointer() {
        let p = |x| POINT { x, y: 10 };
        // Held near the left: it can shrink while it is dragged.
        assert!(stays_under(&ZONE, 600, 400, p(1300)));
        // Held near the right end: it would shrink away from the pointer.
        assert!(!stays_under(&ZONE, 600, 400, p(1900)));
        let r = resized_under(&ZONE, 600, 400, p(1900));
        assert_eq!((r.left, r.right, r.bottom), (1360, 1960, 400));
        // Moved with the keyboard, the pointer may be anywhere.
        assert_eq!(resized_under(&ZONE, 600, 400, p(50)).left, 1000);
    }

    #[test]
    #[ignore = "opens windows"]
    fn dragging_out_of_a_zone_gives_the_size_back() {
        use crate::zoned::test_window::{close, open, rect};
        let h = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        zoned::place(h, rect(0, 0, 500, 500));
        let press = POINT { x: 450, y: 5 };
        let o = Options {
            theme: Theme::current(crate::config::ThemeMode::Dark, false),
            gap: 0,
            trigger: ZoneTrigger::Click,
            together: true,
        };
        // Only clicked: it stays in its zone.
        started(h, press, o);
        ended(press);
        assert!(zoned::size_before(h).is_some());
        // Dragged and let go: the old size, with the pointer over it.
        started(h, press, o);
        layout::move_outer(h, rect(100, 100, 600, 600));
        ended(POINT { x: 550, y: 105 });
        let r = outer(h);
        assert_eq!((r.right - r.left, r.bottom - r.top, r.top), (300, 200, 100));
        assert!(r.left < 550 && r.right > 550);
        assert!(zoned::size_before(h).is_none());
        close(h);
    }

    #[test]
    fn a_click_is_not_a_drag() {
        let mut to = ZONE;
        to.left += 2;
        assert!(!moved(&ZONE, &to));
        to.left += 2;
        assert!(moved(&ZONE, &to));
    }
}
