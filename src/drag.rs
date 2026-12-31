//! What happens while the user drags a window: the zones come up when asked
//! for, a window leaving its zone gets its old size back, and one let go over
//! a zone goes there. The mouse hook says when a drag starts and ends.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::ZoneTrigger;
use crate::joint::Joint;
use crate::theme::Theme;
use crate::zoned::{self, Size};
use crate::{anim, layout, monitors, mouse, overlay, util, winlist};

const TICK_MS: u32 = 15;
const HELD_MS: u32 = 150;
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
    /// It got that size as the drag began.
    restored: bool,
    /// The zones may come up without a right-click: it is an app's window,
    /// not a dialog or a palette.
    auto: bool,
    /// A right-click showed or hid the zones; that wins from then on.
    manual: Option<bool>,
    /// Where the pointer was when last looked at.
    at: Option<POINT>,
    timer: usize,
}

/// A window in a zone, held by its title bar: about to be dragged, or only
/// clicked.
struct Held {
    hwnd: HWND,
    /// Its place in the zone (the outer rectangle).
    start: RECT,
    before: Size,
    /// The button was up already when last looked at.
    up: bool,
    timer: usize,
}

/// A window let go over a zone, about to go there.
struct Landing {
    hwnd: HWND,
    to: RECT,
    before: Option<Size>,
    timer: usize,
}

thread_local! {
    static LANDING: RefCell<Vec<Landing>> = const { RefCell::new(Vec::new()) };
    static DRAG: RefCell<Option<Drag>> = const { RefCell::new(None) };
    static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

fn outer(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r
}

/// Whether a window went from `a` to `b` whole. One that is resized keeps the
/// opposite edge where it is.
fn slid(a: &RECT, b: &RECT) -> bool {
    (a.left != b.left || a.top != b.top)
        && a.right - a.left == b.right - b.left
        && a.bottom - a.top == b.bottom - b.top
}

/// Whether the drag that began at `press` resizes the window. By now it can
/// have moved away from there, and what is at that point says nothing.
fn resizes(hwnd: HWND, press: POINT) -> bool {
    let was = mouse::press_on(hwnd);
    if was.is_some_and(|p| p.zoomed || p.shrunk) {
        return false;
    }
    let was = was.map_or_else(|| outer(hwnd), |p| p.rect);
    !slid(&was, &outer(hwnd)) && takes_border(hwnd, press) && !slid(&was, &outer(hwnd))
}

/// What the window says is at `press`.
fn hit_test(hwnd: HWND, press: POINT) -> u32 {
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
    }
    hit as u32
}

/// Whether pressing the button at `press` takes hold of the window's border.
/// Asked of the window itself, and for apps that run their own resizing, seen
/// from the pointer's shape.
fn takes_border(hwnd: HWND, press: POINT) -> bool {
    match hit_test(hwnd, press) {
        HTCAPTION => return false,
        HTLEFT..=HTBOTTOMRIGHT | HTGROWBOX => return true,
        _ => {}
    }
    unsafe {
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

/// The left button went down at `at` on a window that is in a zone. Held by
/// the title bar, it gets its old size the moment a drag begins.
pub fn pressed(at: POINT) {
    let_go();
    let Some(hwnd) = mouse::pressed_window(at) else {
        return;
    };
    let Some(before) = zoned::size_before(hwnd) else {
        return;
    };
    let start = outer(hwnd);
    let (w, h) = before.at(monitors::dpi_of_window(hwnd));
    if hit_test(hwnd, at) != HTCAPTION {
        return;
    }
    if !same_size(&start, w, h) && !mouse::shrink_on_drag(at, resized_under(&start, w, h, at)) {
        return;
    }
    let timer = unsafe { SetTimer(None, 0, HELD_MS, Some(on_held)) };
    HELD.with(|p| {
        *p.borrow_mut() = Some(Held {
            hwnd,
            start,
            before,
            up: false,
            timer,
        })
    });
}

fn let_go() -> Option<Held> {
    let p = HELD.with(|p| p.borrow_mut().take())?;
    unsafe {
        let _ = KillTimer(None, p.timer);
    }
    Some(p)
}

/// The window got its old size, but no drag came of it: back into the zone.
unsafe extern "system" fn on_held(_: HWND, _: u32, id: usize, _: u32) {
    let over = HELD.with(|p| {
        let mut p = p.borrow_mut();
        let Some(p) = p.as_mut().filter(|p| p.timer == id) else {
            let _ = KillTimer(None, id);
            return false;
        };
        // Asked twice, for a drag whose start is still on its way here.
        let up = mouse::press_on(p.hwnd).is_none_or(|m| m.up);
        std::mem::replace(&mut p.up, up) && up
    });
    if !over {
        return;
    }
    if let Some(p) = let_go() {
        if mouse::press_on(p.hwnd).is_some_and(|m| m.shrunk) {
            layout::move_outer(p.hwnd, p.start);
        }
    }
}

pub fn started(hwnd: HWND, press: POINT, options: Options) {
    stop();
    let held = let_go().filter(|p| p.hwnd == hwnd);
    let was = mouse::press_on(hwnd);
    let restored = held.is_some() && was.is_some_and(|p| p.shrunk);
    let start = match (&held, was) {
        (Some(p), _) => p.start,
        (None, Some(p)) if !p.zoomed => p.rect,
        _ => outer(hwnd),
    };
    let before = held.map(|p| p.before).or_else(|| zoned::size_before(hwnd));
    let resizing = resizes(hwnd, press);
    mouse::set_resizing(resizing);
    let auto = !resizing
        && matches!(options.trigger, ZoneTrigger::Shift | ZoneTrigger::Always)
        && winlist::is_task_window(hwnd);
    let joint = (resizing && options.together)
        .then(|| Joint::start(hwnd))
        .flatten();
    let timer = if auto || joint.is_some() {
        start_timer()
    } else {
        0
    };
    DRAG.with(|d| {
        *d.borrow_mut() = Some(Drag {
            hwnd,
            options,
            start,
            resizing,
            joint,
            before,
            restored,
            auto,
            manual: None,
            at: None,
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
        // These keys end the move, and Windows then puts the pointer back
        // where it was before it. Looked at after the pointer, so a place
        // from before the key still counts.
        if [VK_RETURN, VK_ESCAPE]
            .into_iter()
            .any(crate::winkey::key_held)
        {
            return None;
        }
        d.at = Some(p);
        let now = outer(d.hwnd);
        let has_moved = moved(&d.start, &now);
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
        (false, true) => {
            overlay::close();
        }
        (false, false) => {}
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

impl Landing {
    fn land(self) {
        match self.before {
            Some(b) => zoned::place_from(self.hwnd, self.to, Some(b)),
            None => zoned::place(self.hwnd, self.to),
        }
        winlist::activate(self.hwnd);
    }

    /// Lands once the zones have nearly faded out. In the part a window grows
    /// by, Windows shows a copy of the screen until the window has drawn
    /// itself: with the zones still in it, they lit up for a frame.
    fn soon(mut self) {
        self.timer = unsafe { SetTimer(None, 0, anim::ZONE_LAND_MS, Some(on_land)) };
        if self.timer == 0 {
            return self.land();
        }
        LANDING.with(|l| l.borrow_mut().push(self));
    }
}

unsafe extern "system" fn on_land(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    let due = LANDING.with(|l| {
        let mut l = l.borrow_mut();
        let i = l.iter().position(|w| w.timer == id)?;
        Some(l.remove(i))
    });
    // One that is being dragged again stays with the pointer.
    if let Some(w) = due {
        if IsWindow(Some(w.hwnd)).as_bool() && mouse::moving_window() != Some(w.hwnd) {
            w.land();
        }
    }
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
    let by_key = mouse::ended_by_key();
    // Esc may be up again by now, but the window is back.
    let cancelled = mouse::drag_cancelled() || (by_key && outer(d.hwnd) == d.start);
    let p = d.at.filter(|_| by_key).unwrap_or(p);
    let mut target = None;
    let mut fading = false;
    if overlay::drag_active() {
        // The last look at the pointer was a moment ago.
        overlay::follow(p);
        target = overlay::drag_target();
        fading = overlay::close();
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
        let w = Landing {
            hwnd: d.hwnd,
            to: r,
            before: d.before,
            timer: 0,
        };
        if fading {
            w.soon();
        } else {
            w.land();
        }
        return;
    }
    let now = outer(d.hwnd);
    let Some(size) = d.before else { return };
    if !d.restored && !moved(&d.start, &now) {
        // Only clicked, with a hand that shook: back to where it was.
        if slid(&d.start, &now) {
            layout::move_outer(d.hwnd, d.start);
        }
        return;
    }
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
        // Nudged: back into it.
        started(h, press, o);
        layout::move_outer(h, rect(3, 2, 503, 502));
        ended(press);
        assert_eq!(outer(h), rect(0, 0, 500, 500));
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
    #[ignore = "opens windows"]
    fn the_old_size_is_there_from_the_start_of_the_drag() {
        use crate::zoned::test_window::{close, open_app, pump, rect};
        let h = open_app(rect(50, 50, 350, 250), 100);
        let zone = rect(0, 0, 500, 500);
        let at = POINT { x: 250, y: 10 };
        let to = POINT { x: 258, y: 16 };
        let o = Options {
            theme: Theme::current(crate::config::ThemeMode::Dark, false),
            gap: 0,
            trigger: ZoneTrigger::Click,
            together: true,
        };
        zoned::place(h, zone);
        pump(600);
        let size = || {
            let r = outer(h);
            (r.right - r.left, r.bottom - r.top)
        };
        // Pulled a little, but no drag came of it: back into the zone.
        mouse::test_left(h, WM_LBUTTONDOWN, at);
        pressed(at);
        mouse::test_left(h, WM_MOUSEMOVE, to);
        assert_eq!(size(), (300, 200));
        mouse::test_left(h, WM_LBUTTONUP, to);
        pump(500);
        assert_eq!(outer(h), zone);
        assert!(zoned::size_before(h).is_some());
        // Dragged: small from the start, and it stays so.
        mouse::test_left(h, WM_LBUTTONDOWN, at);
        pressed(at);
        mouse::test_left(h, WM_MOUSEMOVE, to);
        started(h, at, o);
        assert!(!mouse::test_resizing());
        layout::move_outer(h, rect(200, 100, 500, 300));
        mouse::test_left(h, WM_LBUTTONUP, to);
        ended(to);
        pump(400);
        assert_eq!(outer(h), rect(200, 100, 500, 300));
        assert!(zoned::size_before(h).is_none());
        close(h);
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_keyboard_move_lands_where_the_zones_were_lit() {
        use crate::zoned::test_window::{close, open_app, pump, rect};
        let go = |x, y| unsafe { SetCursorPos(x, y).unwrap() };
        let o = Options {
            theme: Theme::current(crate::config::ThemeMode::Dark, false),
            gap: 0,
            trigger: ZoneTrigger::Click,
            together: true,
        };
        let h = open_app(rect(50, 50, 350, 250), 100);
        let right = unsafe { GetSystemMetrics(SM_CXSCREEN) } - 40;
        go(60, 60);
        started(h, util::pointer(), o);
        // By hand: the test's own window is no app's.
        toggle();
        layout::move_outer(h, rect(right - 200, 100, right + 100, 300));
        go(right, 300);
        pump(100);
        let lit = overlay::drag_target().expect("the zones are up");
        assert!(lit.left > 60);
        // Enter: Windows puts the pointer back first.
        go(60, 60);
        mouse::test_ended_by_key(true);
        ended(util::pointer());
        pump(400);
        assert_eq!(layout::visible_frame(h), lit);
        // Esc: the window is back too, and stays there.
        let was = outer(h);
        started(h, util::pointer(), o);
        toggle();
        layout::move_outer(h, rect(50, 50, 350, 250));
        pump(100);
        layout::move_outer(h, was);
        ended(util::pointer());
        pump(400);
        assert_eq!(outer(h), was);
        assert!(zoned::size_before(h).is_some());
        mouse::test_ended_by_key(false);
        close(h);
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_window_lands_once_the_zones_have_faded() {
        use crate::zoned::test_window::{close, open, pump, rect};
        let h = open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250));
        let landing = || Landing {
            hwnd: h,
            to: rect(0, 0, 500, 500),
            before: None,
            timer: 0,
        };
        landing().soon();
        assert_eq!(outer(h), rect(50, 50, 350, 250));
        pump(300);
        assert_eq!(layout::visible_frame(h), rect(0, 0, 500, 500));
        assert!(zoned::size_before(h).is_some());
        // Gone in the meantime: nothing to do.
        landing().soon();
        close(h);
        pump(300);
        assert!(LANDING.with(|l| l.borrow().is_empty()));
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_quick_drag_down_is_no_resizing() {
        use crate::zoned::test_window::{close, open_app, rect};
        let h = open_app(rect(100, 100, 500, 400), 100);
        let at = POINT { x: 300, y: 110 };
        mouse::test_left(h, WM_LBUTTONDOWN, at);
        assert!(!resizes(h, at));
        // The press point is on the top border by now.
        layout::move_outer(h, rect(100, 109, 500, 409));
        assert!(takes_border(h, at));
        assert!(!resizes(h, at));
        layout::move_outer(h, rect(100, 100, 500, 400));
        let border = POINT { x: 300, y: 101 };
        mouse::test_left(h, WM_LBUTTONDOWN, border);
        layout::move_outer(h, rect(100, 103, 500, 400));
        assert!(resizes(h, POINT { x: 300, y: 104 }));
        close(h);
    }

    #[test]
    fn a_window_that_slides_is_not_resized() {
        let mut to = ZONE;
        assert!(!slid(&ZONE, &to));
        // The top border pulled down.
        to.top += 30;
        assert!(!slid(&ZONE, &to));
        to.bottom += 30;
        assert!(slid(&ZONE, &to));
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
