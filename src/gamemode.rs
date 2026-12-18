//! Game and full-screen detection. While a game or other full-screen app has
//! the focus on a monitor, Beckon keeps its bar down there and lets the game
//! have the middle mouse button. The Windows key and Beckon's keyboard
//! shortcuts still work, because they are pressed on purpose.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsZoomed,
};

static ENABLED: AtomicBool = AtomicBool::new(true);
static MIDDLE_CLICK: AtomicBool = AtomicBool::new(false);
/// Cached answer: the monitor a game covers (0 = none) and when it was checked.
static CACHED_MON: AtomicIsize = AtomicIsize::new(0);
static CACHED_AT: AtomicU64 = AtomicU64::new(0);
const CACHE_MS: u64 = 250;

/// Applies the settings: stay hidden in games, and whether the double
/// middle-click still opens the menu there.
pub fn set_options(enabled: bool, middle_click_in_games: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    MIDDLE_CLICK.store(middle_click_in_games, Ordering::Relaxed);
    CACHED_AT.store(0, Ordering::Relaxed);
}

/// "Stay hidden in full-screen apps and games" is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// True when a game or full-screen app has the focus on `monitor`.
pub fn active_on(monitor: HMONITOR) -> bool {
    ENABLED.load(Ordering::Relaxed) && game_monitor().is_some_and(|m| m == monitor.0 as isize)
}

/// True when a game or full-screen app has the focus on any monitor, whether
/// or not "stay hidden in full-screen apps" is on.
pub fn fullscreen_now() -> bool {
    game_monitor().is_some()
}

/// True when a game or full-screen app has the focus on the monitor under `pt`.
pub fn active_at(pt: POINT) -> bool {
    let m = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONULL) };
    !m.is_invalid() && active_on(m)
}

/// True when the double middle-click at `pt` should go to the game instead.
pub fn blocks_middle_click(pt: POINT) -> bool {
    !MIDDLE_CLICK.load(Ordering::Relaxed) && active_at(pt)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Forgets the cached answer (the focused window just moved or resized).
pub fn invalidate() {
    CACHED_AT.store(0, Ordering::Relaxed);
}

/// The monitor the focused full-screen window covers, cached briefly so the
/// mouse hook and the 100 ms bar poll stay cheap.
fn game_monitor() -> Option<isize> {
    let now = now_ms();
    let at = CACHED_AT.load(Ordering::Relaxed);
    if at != 0 && now.saturating_sub(at) < CACHE_MS {
        let m = CACHED_MON.load(Ordering::Relaxed);
        return (m != 0).then_some(m);
    }
    let m = detect().unwrap_or(0);
    CACHED_MON.store(m, Ordering::Relaxed);
    CACHED_AT.store(now.max(1), Ordering::Relaxed);
    (m != 0).then_some(m)
}

fn detect() -> Option<isize> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || is_ours(fg) || is_desktop(fg) {
            return None;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONULL);
        if mon.is_invalid() {
            return None;
        }
        // Windows' own verdict: exclusive Direct3D full screen or presentation
        // mode. Its "busy" state isn't trusted alone, since any always-on-top
        // full-screen overlay sets it; the focused window must cover its
        // monitor (borderless full screen) for that.
        let state = SHQueryUserNotificationState().unwrap_or_default();
        let exclusive = state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE;
        if exclusive || covers(fg, mon) {
            Some(mon.0 as isize)
        } else {
            None
        }
    }
}

/// A borderless full-screen window: covers its whole monitor without being
/// maximized (maximized windows are ordinary windows).
unsafe fn covers(fg: HWND, mon: HMONITOR) -> bool {
    if IsZoomed(fg).as_bool() {
        return false;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(mon, &mut mi).as_bool() {
        return false;
    }
    let m = mi.rcMonitor;
    let mut r = RECT::default();
    GetWindowRect(fg, &mut r).is_ok()
        && r.left <= m.left
        && r.top <= m.top
        && r.right >= m.right
        && r.bottom >= m.bottom
}

unsafe fn is_ours(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    pid == std::process::id()
}

unsafe fn is_desktop(hwnd: HWND) -> bool {
    let mut class = [0u16; 32];
    let n = GetClassNameW(hwnd, &mut class) as usize;
    let name = String::from_utf16_lossy(&class[..n]);
    name == "Progman" || name == "WorkerW" || name == "Shell_TrayWnd"
}

#[cfg(test)]
mod tests {
    #[test]
    fn disabled_never_blocks() {
        super::set_options(false, false);
        assert!(!super::active_at(windows::Win32::Foundation::POINT {
            x: 0,
            y: 0
        }));
    }
}
