//! Which windows sit in zones, and the size each had before, so that dragging
//! one out gives it back.

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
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
    /// The zones changed while it was minimized or maximized: tells when it
    /// is back.
    waiting: Option<Watch>,
    /// Stretched with the keyboard: the zone it started from, and the one the
    /// other end is in.
    ends: Option<(usize, usize)>,
}

/// The windows in `ZONED`, for the mouse hook's thread.
static KNOWN: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Whether the window was put in a zone; it may have left it since.
pub fn known(hwnd: HWND) -> bool {
    let all = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    all.contains(&util::hwnd_to_isize(hwnd))
}

/// To be called when windows were added to `ZONED` or taken out.
fn publish() {
    let now = ZONED.with(|z| z.borrow().iter().map(|e| e.hwnd).collect());
    *KNOWN.lock().unwrap_or_else(|e| e.into_inner()) = now;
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
        waiting: None,
        ends: None,
    };
    ZONED.with(|z| {
        let mut z = z.borrow_mut();
        z.retain(|o| o.hwnd != e.hwnd);
        z.push(e);
    });
    publish();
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
        // Now, and again once a slow app is done.
        let now = layout::visible_frame(hwnd);
        ZONED.with(|z| {
            if let Some(e) = z.borrow_mut().iter_mut().find(|e| e.hwnd == h) {
                e.actual = now;
            }
        });
        resized(&[hwnd]);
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
            // One that is being dragged out isn't in its place any more.
            let dragged = crate::mouse::moving_window() == Some(h);
            if !dragged && !unsafe { IsZoomed(h).as_bool() || IsIconic(h).as_bool() } {
                e.actual = layout::visible_frame(h);
            }
        }
    });
}

/// The window was taken out of its zone.
pub fn forget(hwnd: HWND) {
    let h = util::hwnd_to_isize(hwnd);
    ZONED.with(|z| z.borrow_mut().retain(|e| e.hwnd != h));
    publish();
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
            .filter(|e| e.waiting.is_some() || !waiting)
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
            if on != e.waiting.is_some() {
                e.waiting = on.then(|| Watch::new(util::isize_to_hwnd(h)));
            }
        }
    });
}

/// Hears of the moves and sizes of one window's thread. A window that is no
/// longer maximized gives no other sign.
struct Watch(HWINEVENTHOOK);

impl Watch {
    fn new(hwnd: HWND) -> Watch {
        unsafe extern "system" fn moved(
            _: HWINEVENTHOOK,
            _: u32,
            hwnd: HWND,
            object: i32,
            _: i32,
            _: u32,
            _: u32,
        ) {
            unsafe extern "system" fn due(_: HWND, _: u32, id: usize, _: u32) {
                let _ = KillTimer(None, id);
                windows_changed();
            }
            // Not from here: this can come in the middle of something else.
            if object == OBJID_WINDOW.0 && known(hwnd) && !IsZoomed(hwnd).as_bool() {
                SetTimer(None, 0, 10, Some(due));
            }
        }
        unsafe {
            let mut pid = 0;
            let thread = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            Watch(SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(moved),
                pid,
                thread,
                WINEVENT_OUTOFCONTEXT,
            ))
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.0);
            }
        }
    }
}

/// Called when windows changed: drops the ones that are gone, and brings
/// those to their zone that were away when it changed.
pub fn windows_changed() {
    prune();
    let back = ZONED.with(|z| {
        z.borrow().iter().any(|e| {
            let h = util::isize_to_hwnd(e.hwnd);
            e.waiting.is_some() && !unsafe { IsZoomed(h).as_bool() || IsIconic(h).as_bool() }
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
    publish();
}

/// Real windows for tests.
#[cfg(test)]
pub mod test_window {
    use super::*;
    use windows::core::w;
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};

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

    /// A window as programs make them, no narrower than `min`.
    pub fn open_app(r: RECT, min: i32) -> HWND {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if m == WM_GETMINMAXINFO {
                let min = GetWindowLongPtrW(h, GWLP_USERDATA) as i32;
                (*(l.0 as *mut MINMAXINFO)).ptMinTrackSize.x = min;
                return LRESULT(0);
            }
            DefWindowProcW(h, m, w, l)
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            lpszClassName: w!("BeckonZoneTest"),
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&class);
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("zone test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            SetWindowLongPtrW(h, GWLP_USERDATA, min as isize);
            h
        }
    }

    /// Lets timers and messages run for a while.
    pub fn pump(ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let mut m = MSG::default();
            while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
                unsafe { DispatchMessageW(&m) };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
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
    use windows::Win32::UI::Accessibility::NotifyWinEvent;

    use super::test_window::{close, open, open_app, pump, rect};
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
    fn a_window_too_big_for_its_zone_is_remembered() {
        zones::set_gap(0);
        let work = crate::monitors::all().remove(0).work;
        let h = open_app(rect(50, 50, 750, 350), 600);
        let zone = rect(work.right - 300, work.top, work.right, work.bottom);
        place(h, zone);
        pump(900);
        let r = layout::visible_frame(h);
        assert_eq!((r.right - r.left, r.right), (600, work.right));
        assert_eq!(size_before(h).unwrap().at(96), (700, 300));
        assert_eq!(zone_of(h), Some(zone));
        close(h);
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_maximized_window_follows_once_it_is_back() {
        zones::set_gap(0);
        let m = crate::monitors::all().remove(0);
        let h = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        place(h, zones::rects_for(&m)[0]);
        pump(500);
        unsafe {
            let _ = ShowWindow(h, SW_MAXIMIZE);
        }
        zones::set_gap(20);
        follow_zones(false);
        pump(100);
        assert!(unsafe { IsZoomed(h) }.as_bool());
        unsafe {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        // Windows says so by itself, Wine doesn't.
        unsafe {
            NotifyWinEvent(EVENT_OBJECT_LOCATIONCHANGE, h, OBJID_WINDOW.0, 0);
        }
        pump(300);
        assert!(near(&layout::visible_frame(h), &zones::rects_for(&m)[0], 0));
        zones::set_gap(0);
        close(h);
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
