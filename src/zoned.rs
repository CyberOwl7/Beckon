//! Which windows sit in zones, and the size each had before, so that dragging
//! one out gives it back.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::layout::Frac;
use crate::monitors::Monitor;
use crate::{layout, util, zones};

/// How long a window gets to come to rest after it was put in a zone.
const SETTLE_MS: u32 = 150;
/// How far off (in pixels) a window may be and still count as in its place.
const TOLERANCE: i32 = 8;

/// A window's outer size, and the scale (DPI) it had there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    w: i32,
    h: i32,
    dpi: u32,
}

impl Size {
    /// The same size at another scale.
    pub fn at(self, dpi: u32) -> (i32, i32) {
        let k = dpi as f32 / self.dpi.max(1) as f32;
        let s = |v: i32| (v as f32 * k).round() as i32;
        (s(self.w), s(self.h))
    }
}

struct Zoned {
    hwnd: isize,
    /// Where it was put.
    target: RECT,
    /// Where it ended up: apps can insist on a size of their own.
    actual: RECT,
    /// Its size before it went into a zone.
    before: Option<Size>,
    placed: Instant,
    settled: bool,
    /// It was resized in its zone, and `actual` is not up to date yet.
    moving: bool,
    /// Where it was first put, as shares of the work area: when the zones
    /// change (and change back), its new place is found from this.
    home: Frac,
    /// The zones changed while it was minimized or maximized.
    waiting: bool,
    /// Stretched with the keyboard: the zone it started from, and the one the
    /// other end is in.
    ends: Option<(usize, usize)>,
}

thread_local! {
    static ZONED: RefCell<Vec<Zoned>> = const { RefCell::new(Vec::new()) };
}

pub fn near(a: &RECT, b: &RECT, by: i32) -> bool {
    (a.left - b.left).abs() <= by
        && (a.top - b.top).abs() <= by
        && (a.right - b.right).abs() <= by
        && (a.bottom - b.bottom).abs() <= by
}

/// The window's own size: maximized or minimized, the one it goes back to.
fn size_of(hwnd: HWND) -> Option<Size> {
    let mut r = RECT::default();
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(hwnd, &mut wp).ok()?;
            r = wp.rcNormalPosition;
        } else {
            GetWindowRect(hwnd, &mut r).ok()?;
        }
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (w > 0 && h > 0).then(|| Size {
        w,
        h,
        dpi: crate::monitors::dpi_of_window(hwnd),
    })
}

/// Runs `f` on the window's entry, if it still is where it was put.
fn with_placed<R>(hwnd: HWND, f: impl FnOnce(&mut Zoned) -> R) -> Option<R> {
    if unsafe { IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() } {
        return None;
    }
    let frame = layout::visible_frame(hwnd);
    ZONED.with(|z| {
        let mut z = z.borrow_mut();
        let e = z.iter_mut().find(|e| e.hwnd == util::hwnd_to_isize(hwnd))?;
        // A slow app is still on its way there.
        let on_its_way = e.placed.elapsed() < Duration::from_millis(400);
        (on_its_way || near(&frame, &e.actual, TOLERANCE)).then(|| f(e))
    })
}

/// The size a window in a zone had before, None for one that isn't in a zone.
pub fn size_before(hwnd: HWND) -> Option<Size> {
    with_placed(hwnd, |e| e.before).flatten()
}

/// Where a window in a zone belongs (it may be larger, if the app insists).
pub fn zone_of(hwnd: HWND) -> Option<RECT> {
    with_placed(hwnd, |e| e.target)
}

/// The ends of a window stretched with `stretch`.
pub fn ends(hwnd: HWND) -> Option<(usize, usize)> {
    with_placed(hwnd, |e| e.ends).flatten()
}

/// `place` over the zones from one to another; `ends` tells the next stretch.
pub fn stretch(hwnd: HWND, target: RECT, ends: (usize, usize)) {
    place(hwnd, target);
    let h = util::hwnd_to_isize(hwnd);
    ZONED.with(|z| {
        if let Some(e) = z.borrow_mut().iter_mut().find(|e| e.hwnd == h) {
            e.ends = Some(ends);
        }
    });
}

/// Puts the window in a zone (or several, `target` around them).
pub fn place(hwnd: HWND, target: RECT) {
    let before = size_before(hwnd).or_else(|| size_of(hwnd));
    place_from(hwnd, target, before);
}

/// `place`, for a window that had the size `before` when it was last outside
/// zones.
pub fn place_from(hwnd: HWND, target: RECT, before: Option<Size>) {
    let home = monitor_of(&target).map_or(Frac(0.0, 0.0, 1.0, 1.0), |m| share_of(&target, &m.work));
    put(hwnd, target, before, home);
}

fn monitor_of(r: &RECT) -> Option<Monitor> {
    let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
    crate::monitors::all()
        .into_iter()
        .find(|m| zones::rect_contains(&m.rect, x, y))
}

fn share_of(r: &RECT, work: &RECT) -> Frac {
    let (w, h) = (
        (work.right - work.left).max(1) as f32,
        (work.bottom - work.top).max(1) as f32,
    );
    Frac(
        (r.left - work.left) as f32 / w,
        (r.top - work.top) as f32 / h,
        (r.right - r.left) as f32 / w,
        (r.bottom - r.top) as f32 / h,
    )
}

fn put(hwnd: HWND, target: RECT, before: Option<Size>, home: Frac) {
    layout::place_rect(hwnd, target);
    let e = Zoned {
        hwnd: util::hwnd_to_isize(hwnd),
        target,
        actual: layout::visible_frame(hwnd),
        before,
        placed: Instant::now(),
        settled: false,
        moving: false,
        home,
        waiting: false,
        ends: None,
    };
    ZONED.with(|z| {
        let mut z = z.borrow_mut();
        z.retain(|o| o.hwnd != e.hwnd);
        z.push(e);
    });
    unsafe {
        SetTimer(None, 0, SETTLE_MS, Some(settle));
    }
}

/// Some windows finish their own move loop after a drag ended and put
/// themselves back where the drag left them, and slow ones only get there now.
unsafe extern "system" fn settle(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    let due: Vec<(isize, RECT, RECT)> = ZONED.with(|z| {
        z.borrow_mut()
            .iter_mut()
            .filter(|e| !e.settled && e.placed.elapsed().as_millis() + 20 >= SETTLE_MS as u128)
            .map(|e| {
                e.settled = true;
                (e.hwnd, e.target, e.actual)
            })
            .collect()
    });
    for (h, target, actual) in due {
        let hwnd = util::isize_to_hwnd(h);
        if !IsWindow(Some(hwnd)).as_bool() || crate::mouse::moving_window() == Some(hwnd) {
            continue;
        }
        if near(&layout::visible_frame(hwnd), &actual, 1) && near(&actual, &target, 1) {
            continue;
        }
        layout::place_rect(hwnd, target);
        let now = layout::visible_frame(hwnd);
        ZONED.with(|z| {
            if let Some(e) = z.borrow_mut().iter_mut().find(|e| e.hwnd == h) {
                e.actual = now;
            }
        });
    }
}

/// The windows that are in zones right now, and in sight.
pub fn in_place() -> Vec<HWND> {
    let all: Vec<isize> = ZONED.with(|z| z.borrow().iter().map(|e| e.hwnd).collect());
    all.into_iter()
        .map(util::isize_to_hwnd)
        .filter(|h| {
            unsafe { IsWindowVisible(*h) }.as_bool()
                && !crate::winlist::is_cloaked(*h)
                && zone_of(*h).is_some()
        })
        .collect()
}

/// These windows were resized in their zones and still belong to them, until
/// the zones change.
pub fn resized(windows: &[HWND]) {
    unsafe extern "system" fn arrived(_: HWND, _: u32, id: usize, _: u32) {
        let _ = KillTimer(None, id);
        measure();
    }
    ZONED.with(|z| {
        for e in z.borrow_mut().iter_mut() {
            if windows.iter().any(|h| util::hwnd_to_isize(*h) == e.hwnd) {
                e.placed = Instant::now();
                e.settled = true;
                e.moving = true;
            }
        }
    });
    unsafe {
        SetTimer(None, 0, SETTLE_MS * 2, Some(arrived));
    }
}

/// Notes where the windows from `resized` ended up.
fn measure() {
    ZONED.with(|z| {
        for e in z.borrow_mut().iter_mut().filter(|e| e.moving) {
            e.moving = false;
            let h = util::isize_to_hwnd(e.hwnd);
            if !unsafe { IsZoomed(h).as_bool() || IsIconic(h).as_bool() } {
                e.actual = layout::visible_frame(h);
            }
        }
    });
}

/// The window was taken out of its zone.
pub fn forget(hwnd: HWND) {
    let h = util::hwnd_to_isize(hwnd);
    ZONED.with(|z| z.borrow_mut().retain(|e| e.hwnd != h));
}

/// The zones, the gap or the work area changed: windows in zones move along,
/// once things have settled.
pub fn zones_changed() {
    thread_local! {
        static TIMER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    unsafe extern "system" fn due(_: HWND, _: u32, id: usize, _: u32) {
        let _ = KillTimer(None, id);
        if TIMER.with(|t| t.get()) == id {
            TIMER.with(|t| t.set(0));
            follow_zones(false);
        }
    }
    let new = unsafe { SetTimer(None, 0, 250, Some(due)) };
    let old = TIMER.with(|t| t.replace(new));
    if old != 0 {
        unsafe {
            let _ = KillTimer(None, old);
        }
    }
}

/// Puts every window that is in a zone where that zone is now. Minimized and
/// maximized ones wait until they are back; `waiting` looks only at those.
fn follow_zones(waiting: bool) {
    let list: Vec<(isize, RECT, RECT, Option<Size>, Frac)> = ZONED.with(|z| {
        z.borrow()
            .iter()
            .filter(|e| e.waiting || !waiting)
            .map(|e| (e.hwnd, e.target, e.actual, e.before, e.home))
            .collect()
    });
    if list.is_empty() {
        return;
    }
    let mut known: Vec<(usize, Vec<RECT>)> = Vec::new();
    for (h, target, actual, before, home) in list {
        let hwnd = util::isize_to_hwnd(h);
        let away = unsafe { IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() };
        if away {
            set_waiting(h, true);
            continue;
        }
        set_waiting(h, false);
        if !near(&layout::visible_frame(hwnd), &actual, TOLERANCE)
            || crate::mouse::moving_window() == Some(hwnd)
        {
            continue;
        }
        let Some(m) = monitor_of(&target) else {
            continue;
        };
        if !known.iter().any(|(n, _)| *n == m.number) {
            known.push((m.number, zones::rects_for(&m)));
        }
        let rects = &known.iter().find(|(n, _)| *n == m.number).unwrap().1;
        let was = zones::zone_rect(m.work, home, 0);
        if let Some(to) = zones::closest(rects, &was).filter(|to| *to != target) {
            put(hwnd, to, before, home);
        }
    }
}

fn set_waiting(h: isize, on: bool) {
    ZONED.with(|z| {
        if let Some(e) = z.borrow_mut().iter_mut().find(|e| e.hwnd == h) {
            e.waiting = on;
        }
    });
}

/// Called when windows changed: drops the ones that are gone, and brings
/// those to their zone that were away when it changed.
pub fn windows_changed() {
    prune();
    let back = ZONED.with(|z| {
        z.borrow().iter().any(|e| {
            let h = util::isize_to_hwnd(e.hwnd);
            e.waiting && !unsafe { IsZoomed(h).as_bool() || IsIconic(h).as_bool() }
        })
    });
    if back {
        follow_zones(true);
    }
}

fn prune() {
    ZONED.with(|z| {
        z.borrow_mut()
            .retain(|e| unsafe { IsWindow(Some(util::isize_to_hwnd(e.hwnd))).as_bool() })
    });
}

/// Real windows for tests.
#[cfg(test)]
pub mod test_window {
    use super::*;
    use windows::core::w;

    /// A visible window of a standard class at `r`, outer rectangle.
    pub fn open(style: WINDOW_STYLE, r: RECT) -> HWND {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("zone test"),
                style | WS_VISIBLE,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap()
    }

    pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn close(h: HWND) {
        unsafe {
            let _ = DestroyWindow(h);
        }
        prune();
    }
}

#[cfg(test)]
mod tests {
    use super::test_window::{close, open, rect};
    use super::*;

    #[test]
    #[ignore = "opens windows"]
    fn a_window_in_a_zone_keeps_its_first_size() {
        let h = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        assert!(size_before(h).is_none());
        place(h, rect(0, 0, 400, 500));
        assert!(near(&layout::visible_frame(h), &rect(0, 0, 400, 500), 0));
        // On to the next zone: still the size from before the first one.
        place(h, rect(400, 0, 700, 500));
        assert_eq!(size_before(h).unwrap().at(96), (300, 200));
        // Moved away by hand (once it had settled): no longer in a zone.
        ZONED.with(|z| z.borrow_mut()[0].placed -= Duration::from_secs(1));
        layout::move_outer(h, rect(100, 100, 400, 600));
        assert!(size_before(h).is_none());
        close(h);
        assert!(ZONED.with(|z| z.borrow().is_empty()));
    }

    #[test]
    #[ignore = "opens windows"]
    fn windows_follow_their_zones() {
        zones::set_gap(0);
        let m = crate::monitors::all().remove(0);
        let left = zones::rects_for(&m)[0];
        let h = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        let away = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        place(h, left);
        place(away, left);
        unsafe {
            let _ = ShowWindow(away, SW_MINIMIZE);
        }
        zones::set_gap(20);
        let now = zones::rects_for(&m)[0];
        assert_ne!(now, left);
        follow_zones(false);
        assert!(near(&layout::visible_frame(h), &now, 0));
        assert_eq!(size_before(h).unwrap().at(96), (300, 200));
        // Minimized meanwhile: once it is back.
        unsafe {
            let _ = ShowWindow(away, SW_RESTORE);
        }
        windows_changed();
        assert!(near(&layout::visible_frame(away), &now, 0));
        zones::set_gap(0);
        close(h);
        close(away);
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_dialog_goes_to_the_middle_of_its_zone() {
        let h = open(WS_CAPTION | WS_SYSMENU, rect(50, 50, 250, 150));
        place(h, rect(0, 0, 400, 500));
        assert_eq!(layout::visible_frame(h), rect(100, 200, 300, 300));
        close(h);
    }

    #[test]
    fn sizes_follow_the_scale() {
        let s = Size {
            w: 1000,
            h: 600,
            dpi: 96,
        };
        assert_eq!(s.at(96), (1000, 600));
        assert_eq!(s.at(120), (1250, 750));
    }
}
