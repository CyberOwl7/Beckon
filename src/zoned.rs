//! Which windows sit in zones, and the size each had before, so that dragging
//! one out gives it back.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::{layout, util};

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

/// Puts the window in a zone (or several, `target` around them).
pub fn place(hwnd: HWND, target: RECT) {
    let before = size_before(hwnd).or_else(|| size_of(hwnd));
    place_from(hwnd, target, before);
}

/// `place`, for a window that had the size `before` when it was last outside
/// zones.
pub fn place_from(hwnd: HWND, target: RECT, before: Option<Size>) {
    layout::place_rect(hwnd, target);
    let e = Zoned {
        hwnd: util::hwnd_to_isize(hwnd),
        target,
        actual: layout::visible_frame(hwnd),
        before,
        placed: Instant::now(),
        settled: false,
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

/// Puts a window back where its zone is, after a drag that was cancelled.
pub fn put_back(hwnd: HWND) {
    let h = util::hwnd_to_isize(hwnd);
    let e = ZONED.with(|z| {
        z.borrow()
            .iter()
            .find(|e| e.hwnd == h)
            .map(|e| (e.target, e.before))
    });
    if let Some((target, before)) = e {
        place_from(hwnd, target, before);
    }
}

/// The window was taken out of its zone.
pub fn forget(hwnd: HWND) {
    let h = util::hwnd_to_isize(hwnd);
    ZONED.with(|z| z.borrow_mut().retain(|e| e.hwnd != h));
}

/// Drops windows that are gone.
pub fn prune() {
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
