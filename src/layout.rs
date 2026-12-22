//! Snapping a window to a fraction of its monitor's work area.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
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
pub fn work_area(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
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
}

fn place_once(hwnd: HWND, target: RECT) {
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

pub fn snap(hwnd: HWND, s: Snap) {
    if s == Snap::Maximize {
        crate::winlist::show_cmd(hwnd, SW_MAXIMIZE);
        return;
    }
    if let Some(area) = work_area(hwnd) {
        place(hwnd, area, s.frac(), 0);
    }
}
