//! Monitor enumeration, numbered left to right starting at 1.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

#[derive(Debug, Clone)]
pub struct Monitor {
    pub handle: HMONITOR,
    /// 1-based, ordered left to right (then top to bottom).
    pub number: usize,
    pub rect: RECT,
    pub work: RECT,
    pub dpi: u32,
}

impl Monitor {
    pub fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }
}

unsafe extern "system" fn collect(h: HMONITOR, _dc: HDC, _r: *mut RECT, data: LPARAM) -> BOOL {
    let out = &mut *(data.0 as *mut Vec<HMONITOR>);
    out.push(h);
    BOOL(1)
}

/// The scale (as DPI) of the monitor a window is on.
pub fn dpi_of_window(hwnd: HWND) -> u32 {
    let (mut dx, mut dy) = (96u32, 96u32);
    unsafe {
        let m = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
    }
    dx
}

fn info(h: HMONITOR) -> Option<MONITORINFO> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(h, &mut mi).as_bool() }.then_some(mi)
}

/// The part of the monitor no docked bar holds, as it is now.
pub fn work_area(h: HMONITOR) -> Option<RECT> {
    info(h).map(|mi| mi.rcWork)
}

pub fn all() -> Vec<Monitor> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut _ as isize),
        );
    }
    let mut out: Vec<Monitor> = handles
        .into_iter()
        .filter_map(|h| {
            let mi = info(h)?;
            let (mut dx, mut dy) = (96u32, 96u32);
            unsafe {
                let _ = GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            }
            Some(Monitor {
                handle: h,
                number: 0,
                rect: mi.rcMonitor,
                work: mi.rcWork,
                dpi: dx.max(96),
            })
        })
        .collect();
    out.sort_by_key(|m| (m.rect.left, m.rect.top));
    for (i, m) in out.iter_mut().enumerate() {
        m.number = i + 1;
    }
    out
}
