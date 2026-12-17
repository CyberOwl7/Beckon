//! Small Win32 helpers shared by the modules.

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// Window class of Beckon's hidden main window. The guard and the CLI find it by this name.
pub const MAIN_CLASS: &str = "Beckon.Main";

pub fn enable_per_monitor_dpi() {
    // Fails harmlessly if a manifest already set it.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

pub fn pcwstr(s: &HSTRING) -> PCWSTR {
    PCWSTR(s.as_ptr())
}

pub fn hwnd_to_isize(h: HWND) -> isize {
    h.0 as isize
}

pub fn isize_to_hwnd(v: isize) -> HWND {
    HWND(v as *mut core::ffi::c_void)
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes `path` through a temp file and a rename, so a crash or a full disk
/// never leaves a half-written file.
pub fn write_atomic(path: &std::path::Path, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}
