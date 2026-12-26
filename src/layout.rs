//! Snapping a window to a fraction of its monitor's work area.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// A region of the work area as fractions (x, y, w, h) in 0..=1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frac(pub f32, pub f32, pub f32, pub f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Snap {
    LeftHalf,
    RightHalf,
    LeftThird,
    CenterThird,
    RightThird,
    LeftTwoThirds,
    CenterTwoThirds,
    RightTwoThirds,
    Maximize,
}

pub const ALL: [(Snap, &str); 9] = [
    (Snap::LeftHalf, "Left half"),
    (Snap::RightHalf, "Right half"),
    (Snap::Maximize, "Maximize"),
    (Snap::LeftThird, "Left third"),
    (Snap::CenterThird, "Center third"),
    (Snap::RightThird, "Right third"),
    (Snap::LeftTwoThirds, "Left two thirds"),
    (Snap::CenterTwoThirds, "Center two thirds"),
    (Snap::RightTwoThirds, "Right two thirds"),
];

impl Snap {
    pub fn frac(self) -> Frac {
        let t = 1.0 / 3.0;
        match self {
            Snap::LeftHalf => Frac(0.0, 0.0, 0.5, 1.0),
            Snap::RightHalf => Frac(0.5, 0.0, 0.5, 1.0),
            Snap::LeftThird => Frac(0.0, 0.0, t, 1.0),
            Snap::CenterThird => Frac(t, 0.0, t, 1.0),
            Snap::RightThird => Frac(2.0 * t, 0.0, t, 1.0),
            Snap::LeftTwoThirds => Frac(0.0, 0.0, 2.0 * t, 1.0),
            Snap::CenterTwoThirds => Frac(t / 2.0, 0.0, 2.0 * t, 1.0),
            Snap::RightTwoThirds => Frac(t, 0.0, 2.0 * t, 1.0),
            Snap::Maximize => Frac(0.0, 0.0, 1.0, 1.0),
        }
    }
}

/// The monitor work area (screen minus docked bars) that `hwnd` is on.
fn work_area_of(hwnd: HWND) -> Option<RECT> {
    work_area(&visible_frame(hwnd))
}

/// The work area of the monitor most of `r` is on.
fn work_area(r: &RECT) -> Option<RECT> {
    unsafe {
        let mon = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(mon, &mut mi).as_bool().then_some(mi.rcWork)
    }
}

/// Places `hwnd` so its visible frame fills `frac` of `area`, with `gap` pixels around.
pub fn place(hwnd: HWND, area: RECT, frac: Frac, gap: i32) {
    let aw = (area.right - area.left) as f32;
    let ah = (area.bottom - area.top) as f32;
    let left = area.left + (frac.0 * aw).round() as i32 + gap;
    let top = area.top + (frac.1 * ah).round() as i32 + gap;
    let right = area.left + ((frac.0 + frac.2) * aw).round() as i32 - gap;
    let bottom = area.top + ((frac.1 + frac.3) * ah).round() as i32 - gap;
    place_rect(
        hwnd,
        RECT {
            left,
            top,
            right,
            bottom,
        },
    );
}

/// The window as it is seen, without its invisible resize borders.
pub fn visible_frame(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            let _ = GetWindowRect(h, &mut r);
        }
    }
    r
}

/// Whether the window can't be resized: an ordinary caption, but neither a
/// border to drag nor a maximize button. Apps that draw their own frame often
/// lack those too, and don't count.
fn fixed_size(hwnd: HWND) -> bool {
    let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32);
    style.contains(WS_CAPTION) && !style.contains(WS_THICKFRAME) && !style.contains(WS_MAXIMIZEBOX)
}

/// A `w` by `h` window in the middle of `target`.
fn centered(w: i32, h: i32, target: RECT) -> RECT {
    let left = (target.left + target.right - w) / 2;
    let top = (target.top + target.bottom - h) / 2;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// How far to move a window that came out as `frame` so that it stays inside
/// `work` (its top left corner first).
fn back_inside(frame: &RECT, work: &RECT) -> (i32, i32) {
    let shift = |lo: i32, hi: i32, min: i32, max: i32| (max - hi).min(0).max(min - lo);
    (
        shift(frame.left, frame.right, work.left, work.right),
        shift(frame.top, frame.bottom, work.top, work.bottom),
    )
}

/// Moves `hwnd` so its visible frame is exactly `target`. Windows 10/11 windows have
/// invisible resize borders, so the window rect is grown by their size.
pub fn place_rect(hwnd: HWND, target: RECT) {
    let before = crate::monitors::dpi_of_window(hwnd);
    place_once(hwnd, target);
    // On a monitor with another scale the app sizes itself anew, and its
    // borders change: place it once more now that it is there.
    if crate::monitors::dpi_of_window(hwnd) != before {
        place_once(hwnd, target);
    }
    // An app that insists on more room than this must not reach off the
    // screen, or into the next one.
    let frame = visible_frame(hwnd);
    let too_big = frame.right - frame.left > target.right - target.left
        || frame.bottom - frame.top > target.bottom - target.top;
    let same_place = (frame.left - target.left).abs() <= 2 && (frame.top - target.top).abs() <= 2;
    if let Some(work) = (too_big && same_place)
        .then(|| work_area(&target))
        .flatten()
    {
        let (dx, dy) = back_inside(&frame, &work);
        if (dx, dy) != (0, 0) {
            let mut win = RECT::default();
            // Queued only if it is busy: where it ends up is looked at next.
            let how = if crate::winlist::responsive(hwnd) {
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
            } else {
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
            };
            unsafe {
                let _ = GetWindowRect(hwnd, &mut win);
                let _ = SetWindowPos(hwnd, None, win.left + dx, win.top + dy, 0, 0, how);
            }
        }
    }
}

fn place_once(hwnd: HWND, mut target: RECT) {
    // A busy or hung app gets the same requests queued, and does them when it
    // answers again: waiting for it would freeze Beckon.
    let busy = !crate::winlist::responsive(hwnd);
    unsafe {
        let restore = IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool();
        if restore && busy {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        } else if restore {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let mut win = RECT::default();
        let mut vis = RECT::default();
        let _ = GetWindowRect(hwnd, &mut win);
        let have_vis = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut vis as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        // Not restored yet, its borders can't be read: it is then placed
        // without making up for them, a few pixels smaller.
        let (dl, dt, dr, db) = if have_vis && !(restore && busy) {
            (
                vis.left - win.left,
                vis.top - win.top,
                win.right - vis.right,
                win.bottom - vis.bottom,
            )
        } else {
            (0, 0, 0, 0)
        };
        if have_vis && !(restore && busy) && fixed_size(hwnd) {
            target = centered(vis.right - vis.left, vis.bottom - vis.top, target);
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            target.left - dl,
            target.top - dt,
            (target.right - target.left) + dl + dr,
            (target.bottom - target.top) + dt + db,
            if busy {
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
            } else {
                SWP_NOZORDER | SWP_NOACTIVATE
            },
        );
    }
}

/// Moves `hwnd` so its outer rectangle, borders included, is `r`.
pub fn move_outer(hwnd: HWND, r: RECT) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

pub fn snap(hwnd: HWND, s: Snap) {
    if s == Snap::Maximize {
        crate::winlist::show_cmd(hwnd, SW_MAXIMIZE);
        return;
    }
    if let Some(area) = work_area_of(hwnd) {
        place(hwnd, area, s.frac(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn windows_too_big_for_their_place_stay_on_the_screen() {
        let work = r(0, 0, 3440, 1440);
        // 80 px over the right edge, as a wide app in the last quarter.
        assert_eq!(back_inside(&r(2580, 0, 3520, 1440), &work), (-80, 0));
        // It fits: nothing moves.
        assert_eq!(back_inside(&r(860, 0, 2000, 1440), &work), (0, 0));
        // Larger than the screen: its top left corner stays in sight.
        assert_eq!(back_inside(&r(0, 0, 3440, 1600), &work), (0, 0));
        assert_eq!(back_inside(&r(100, 100, 3600, 1700), &work), (-100, -100));
    }

    #[test]
    fn fixed_windows_are_centered() {
        assert_eq!(
            centered(400, 200, r(0, 0, 1000, 1000)),
            r(300, 400, 700, 600)
        );
    }
}
