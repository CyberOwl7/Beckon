//! Monitor enumeration, numbered left to right starting at 1.

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow,
    DISPLAY_DEVICEW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;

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

/// The scale (as DPI) of a monitor, at least 96.
pub fn dpi(h: HMONITOR) -> u32 {
    let (mut dx, mut dy) = (96u32, 96u32);
    let _ = unsafe { GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    dx.max(96)
}

/// The scale (as DPI) of the monitor a window is on.
pub fn dpi_of_window(hwnd: HWND) -> u32 {
    dpi(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

/// The monitor at (or nearest to) `p`: all of it, its work area, and its DPI.
pub fn at(p: POINT) -> (RECT, RECT, u32) {
    let m = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
    let mi = info(m).unwrap_or_default();
    (mi.rcMonitor, mi.rcWork, dpi(m))
}

/// What Windows says of a monitor; None if it is gone.
pub fn info(h: HMONITOR) -> Option<MONITORINFO> {
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(h, &mut mi).as_bool() }.then_some(mi)
}

/// Windows' lasting name of a monitor (`\\?\DISPLAY#...`), the same after a
/// restart. It is what Windows keeps wallpapers under.
pub fn device_path(h: HMONITOR) -> Option<String> {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let mut d = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    unsafe {
        GetMonitorInfoW(h, &mut mi as *mut _ as *mut MONITORINFO)
            .as_bool()
            .then_some(())?;
        EnumDisplayDevicesW(
            PCWSTR(mi.szDevice.as_ptr()),
            0,
            &mut d,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
        .then_some(())?;
    }
    let n = d.DeviceID.iter().position(|c| *c == 0)?;
    (n > 0).then(|| String::from_utf16_lossy(&d.DeviceID[..n]))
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
            Some(Monitor {
                handle: h,
                number: 0,
                rect: mi.rcMonitor,
                work: mi.rcWork,
                dpi: dpi(h),
            })
        })
        .collect();
    out.sort_by_key(|m| (m.rect.left, m.rect.top));
    for (i, m) in out.iter_mut().enumerate() {
        m.number = i + 1;
    }
    out
}
