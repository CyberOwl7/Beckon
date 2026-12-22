//! Keys Explorer answers, taken over while Beckon is the shell (Win+M and
//! Win+Shift+M also while Explorer runs, since its undo needs its taskbar): Win+R, Win+E,
//! Win+I, Win+D, Win+M, Win+Shift+M, Win+P, Win+K, Win+X, Win+Shift+S,
//! Win+PrtScn, Win+Arrows and Win+Shift+Left/Right/Up, plus the volume and
//! media keys apps leave unhandled (HSHELL_APPCOMMAND).

use std::cell::RefCell;

use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{FOLDERID_Screenshots, SHGetKnownFolderPath, KF_FLAG_CREATE};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Posted to the main window with a `ShellKey` in wParam.
pub const WM_BECKON_SHELLKEY: u32 = WM_APP + 62;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShellKey {
    Run = 1,
    Files = 2,
    Settings = 3,
    Desktop = 4,
    MinimizeAll = 5,
    RestoreAll = 6,
    Project = 7,
    Cast = 8,
    PowerMenu = 9,
    Snip = 10,
    Screenshot = 11,
    SnapLeft = 12,
    SnapRight = 13,
    SnapUp = 14,
    SnapDown = 15,
    MonitorPrev = 16,
    MonitorNext = 17,
    StretchUp = 18,
}

impl ShellKey {
    pub fn from_wparam(v: usize) -> Option<ShellKey> {
        use ShellKey::*;
        Some(match v {
            1 => Run,
            2 => Files,
            3 => Settings,
            4 => Desktop,
            5 => MinimizeAll,
            6 => RestoreAll,
            7 => Project,
            8 => Cast,
            9 => PowerMenu,
            10 => Snip,
            11 => Screenshot,
            12 => SnapLeft,
            13 => SnapRight,
            14 => SnapUp,
            15 => SnapDown,
            16 => MonitorPrev,
            17 => MonitorNext,
            18 => StretchUp,
            _ => return None,
        })
    }
}

/// The shell key for `vk` pressed with the Windows key (Ctrl and Alt not held).
pub fn key_for(vk: VIRTUAL_KEY, shift: bool) -> Option<ShellKey> {
    use ShellKey::*;
    Some(match (vk.0, shift) {
        (0x52, false) => Run,      // R
        (0x45, false) => Files,    // E
        (0x49, false) => Settings, // I
        (0x44, false) => Desktop,  // D
        (0x4D, false) => MinimizeAll,
        (0x4D, true) => RestoreAll,
        (0x50, false) => Project, // P
        (0x4B, false) => Cast,    // K
        (0x58, false) => PowerMenu,
        (0x53, true) => Snip, // Shift+S
        (v, _) if v == VK_SNAPSHOT.0 => Screenshot,
        (v, false) if v == VK_LEFT.0 => SnapLeft,
        (v, false) if v == VK_RIGHT.0 => SnapRight,
        (v, false) if v == VK_UP.0 => SnapUp,
        (v, false) if v == VK_DOWN.0 => SnapDown,
        (v, true) if v == VK_LEFT.0 => MonitorPrev,
        (v, true) if v == VK_RIGHT.0 => MonitorNext,
        (v, true) if v == VK_UP.0 => StretchUp,
        _ => return None,
    })
}

thread_local! {
    /// Windows Win+D minimized, to bring back on the next Win+D.
    static SHOWN_DESKTOP: RefCell<Vec<Minimized>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Minimized {
    hwnd: isize,
    /// It was seen gone since. (Minimizing takes a moment, and a window
    /// without a minimize button may stay.)
    gone: bool,
}

pub fn perform(k: ShellKey) {
    tracing::info!(?k, "shell key");
    match k {
        ShellKey::Run => run_dialog(),
        ShellKey::Files => {
            let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
            crate::apps::open(&home);
        }
        ShellKey::Settings => crate::apps::open("ms-settings:"),
        ShellKey::Desktop => toggle_desktop(),
        ShellKey::MinimizeAll => {
            // Kept so Win+Shift+M (or Win+D) can bring them back.
            minimize_all();
        }
        ShellKey::RestoreAll => restore_all(),
        ShellKey::Project => crate::apps::open("ms-settings-displays-topology:projection"),
        ShellKey::Cast => crate::apps::open("ms-settings-connectabledevices:devicediscovery"),
        ShellKey::Snip => crate::apps::open("ms-screenclip:"),
        ShellKey::Screenshot => {
            std::thread::spawn(|| {
                if let Err(e) = screenshot() {
                    tracing::error!("screenshot failed: {e}");
                }
            });
        }
        ShellKey::SnapLeft => snap_step(-1),
        ShellKey::SnapRight => snap_step(1),
        ShellKey::SnapUp => {
            if let Some(h) = snap_target() {
                crate::winlist::show_cmd(h, SW_MAXIMIZE);
            }
        }
        ShellKey::SnapDown => unsafe {
            if let Some(h) = snap_target() {
                crate::winlist::show_cmd(
                    h,
                    if IsZoomed(h).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MINIMIZE
                    },
                );
            }
        },
        ShellKey::MonitorPrev => move_monitor(-1),
        ShellKey::MonitorNext => move_monitor(1),
        ShellKey::StretchUp => stretch_up(),
        // Handled by the caller (opens Beckon's menu at the pointer).
        ShellKey::PowerMenu => {}
    }
}

// ---------- Win+arrows ----------

fn snap_target() -> Option<HWND> {
    let h = unsafe { GetForegroundWindow() };
    (!h.is_invalid() && crate::winlist::is_task_window(h)).then_some(h)
}

/// The zones of a monitor, left to right: the monitor's zone layout, or its
/// two halves when it has none.
fn zone_rects(m: &crate::monitors::Monitor) -> Vec<RECT> {
    // From the settings in use: reading config.toml from disk on each
    // press was a file read on the UI thread per Win+arrow.
    let gap = crate::zones::gap().min(64) as i32;
    let mut fracs = crate::zones::layout_for(m);
    if fracs.len() < 2 {
        fracs = vec![
            crate::layout::Frac(0.0, 0.0, 0.5, 1.0),
            crate::layout::Frac(0.5, 0.0, 0.5, 1.0),
        ];
    }
    let mut rects: Vec<RECT> = fracs
        .into_iter()
        .map(|f| crate::zones::zone_rect(m.work, f, gap))
        .collect();
    rects.sort_by_key(|r| (r.left, r.top));
    rects
}

fn visible_frame(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(
            h,
            windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS,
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

/// Win+Left / Win+Right: move the window one zone over, onto the next
/// monitor past the last zone.
fn snap_step(dir: i32) {
    let Some(h) = snap_target() else { return };
    let mut monitors = crate::monitors::all();
    monitors.sort_by_key(|m| (m.rect.left, m.rect.top));
    let frame = visible_frame(h);
    let (cx, cy) = (
        (frame.left + frame.right) / 2,
        (frame.top + frame.bottom) / 2,
    );
    let Some(mi) = monitors.iter().position(|m| {
        cx >= m.rect.left && cx < m.rect.right && cy >= m.rect.top && cy < m.rect.bottom
    }) else {
        return;
    };
    let rects = zone_rects(&monitors[mi]);
    let near = |a: &RECT, b: &RECT| {
        (a.left - b.left).abs() < 24
            && (a.right - b.right).abs() < 24
            && (a.top - b.top).abs() < 24
            && (a.bottom - b.bottom).abs() < 24
    };
    let zoomed = unsafe { IsZoomed(h).as_bool() };
    let current = (!zoomed)
        .then(|| rects.iter().position(|r| near(r, &frame)))
        .flatten();
    let target = match current {
        Some(i) => {
            let j = i as i32 + dir;
            if j >= 0 && (j as usize) < rects.len() {
                Some(rects[j as usize])
            } else {
                // Past the edge: the nearest zone of the neighbouring monitor.
                let k = mi as i32 + dir;
                (k >= 0 && (k as usize) < monitors.len()).then(|| {
                    let other = zone_rects(&monitors[k as usize]);
                    if dir < 0 {
                        *other.last().unwrap()
                    } else {
                        other[0]
                    }
                })
            }
        }
        // Not in a zone yet: the zone on that side of this monitor.
        None => Some(if dir < 0 {
            rects[0]
        } else {
            *rects.last().unwrap()
        }),
    };
    if let Some(t) = target {
        crate::layout::place_rect(h, t);
    }
}

/// Win+Shift+Left / Win+Shift+Right: the window to the monitor before or
/// after its own (monitors ordered left to right, then top to bottom;
/// wrapping), keeping its place, size and maximized state, as Windows does.
fn move_monitor(dir: i32) {
    let Some(h) = snap_target() else { return };
    let mut monitors = crate::monitors::all();
    if monitors.len() < 2 {
        return;
    }
    monitors.sort_by_key(|m| (m.rect.left, m.rect.top));
    let current = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromWindow(
            h,
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
        )
    };
    let i = monitors
        .iter()
        .position(|m| m.handle == current)
        .unwrap_or(0) as i32;
    let n = monitors.len() as i32;
    let j = (i + dir).rem_euclid(n) as usize;
    crate::winlist::move_to_monitor(h, monitors[j].handle);
}

/// Win+Shift+Up: stretch the window to the full height of its monitor's
/// work area, keeping its left edge and width.
fn stretch_up() {
    let Some(h) = snap_target() else { return };
    if unsafe { IsZoomed(h).as_bool() } {
        return;
    }
    let frame = visible_frame(h);
    let cx = (frame.left + frame.right) / 2;
    let cy = (frame.top + frame.bottom) / 2;
    let Some(m) = crate::monitors::all()
        .into_iter()
        .find(|m| cx >= m.rect.left && cx < m.rect.right && cy >= m.rect.top && cy < m.rect.bottom)
    else {
        return;
    };
    crate::layout::place_rect(
        h,
        RECT {
            left: frame.left,
            top: m.work.top,
            right: frame.right,
            bottom: m.work.bottom,
        },
    );
}

// ---------- Show desktop ----------

fn cloaked(h: HWND) -> bool {
    let mut c = 0u32;
    unsafe {
        DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut c as *mut u32 as *mut _, 4).is_ok() && c != 0
    }
}

/// Visible, unminimized app windows of other processes.
fn app_windows() -> Vec<HWND> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::core::BOOL {
        let out = &mut *(l.0 as *mut Vec<HWND>);
        if IsWindowVisible(h).as_bool()
            && !IsIconic(h).as_bool()
            && crate::winlist::is_task_window(h)
            && !cloaked(h)
        {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid != std::process::id() {
                out.push(h);
            }
        }
        true.into()
    }
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

/// Minimizes every app window and remembers which, for `restore_all`.
fn minimize_all() {
    use windows::Win32::Foundation::{
        GetLastError, SetLastError, ERROR_ACCESS_DENIED, WIN32_ERROR,
    };
    let list = app_windows();
    for h in &list {
        unsafe {
            SetLastError(WIN32_ERROR(0));
            let _ = ShowWindowAsync(*h, SW_MINIMIZE);
            if GetLastError() == ERROR_ACCESS_DENIED {
                // An admin window: it does take the system command.
                let sc = WPARAM(SC_MINIMIZE as usize);
                let _ = PostMessageW(Some(*h), WM_SYSCOMMAND, sc, LPARAM(0));
            }
        }
    }
    let list = list
        .into_iter()
        .map(|h| Minimized {
            hwnd: h.0 as isize,
            gone: false,
        })
        .collect();
    SHOWN_DESKTOP.with(|s| {
        let mut s = s.borrow_mut();
        let old = std::mem::take(&mut *s);
        *s = remember(list, old, away);
    });
}

/// The windows to bring back: those minimized `now`, then the ones from
/// `before` that are still away. Pressing the keys again loses none.
fn remember(
    now: Vec<Minimized>,
    before: Vec<Minimized>,
    away: impl Fn(isize) -> bool,
) -> Vec<Minimized> {
    let mut list = now;
    for m in before {
        if !list.iter().any(|x| x.hwnd == m.hwnd) && away(m.hwnd) {
            list.push(m);
        }
    }
    list
}

/// Called when windows changed: forgets the ones the user brought back, so
/// that closing one to the tray later doesn't make Win+D reopen it.
pub fn windows_changed() {
    SHOWN_DESKTOP.with(|s| forget_returned(&mut s.borrow_mut(), away));
}

fn forget_returned(list: &mut Vec<Minimized>, away: impl Fn(isize) -> bool) {
    list.retain_mut(|m| {
        let now = away(m.hwnd);
        let returned = m.gone && !now;
        m.gone |= now;
        !returned
    });
}

/// Minimized, or hidden by its app when that happened (to the tray).
fn away(h: isize) -> bool {
    let h = crate::util::isize_to_hwnd(h);
    unsafe {
        IsWindow(Some(h)).as_bool() && (IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool())
    }
}

fn restore_all() {
    let list = SHOWN_DESKTOP.with(|s| std::mem::take(&mut *s.borrow_mut()));
    // Bottom first, so the window that was in front ends up in front again.
    let mut waiting = Vec::new();
    for m in list.iter().rev() {
        let h = crate::util::isize_to_hwnd(m.hwnd);
        unsafe {
            if away(m.hwnd) {
                let _ = ShowWindowAsync(h, SW_RESTORE);
                waiting.push(m.hwnd);
            }
        }
    }
    if waiting.is_empty() {
        return;
    }
    // Some windows ignore the first request (apps that run as administrator,
    // or that handle minimizing themselves): try again the other ways.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        for raw in waiting {
            let h = crate::util::isize_to_hwnd(raw);
            unsafe {
                if !IsWindow(Some(h)).as_bool() || !IsIconic(h).as_bool() {
                    continue;
                }
                let _ = OpenIcon(h);
                let _ = PostMessageW(
                    Some(h),
                    WM_SYSCOMMAND,
                    WPARAM(SC_RESTORE as usize),
                    LPARAM(0),
                );
                std::thread::sleep(std::time::Duration::from_millis(200));
                if IsIconic(h).as_bool() {
                    let mut pid = 0u32;
                    GetWindowThreadProcessId(h, Some(&mut pid));
                    tracing::warn!(
                        exe = crate::util::exe_of_pid(pid).unwrap_or_default(),
                        "window stayed minimized after Win+Shift+M"
                    );
                }
            }
        }
    });
}

/// Win+D: minimize every window, or bring back the ones it minimized.
pub fn toggle_desktop() {
    let pending = SHOWN_DESKTOP.with(|s| {
        s.borrow().iter().any(|m| unsafe {
            let h = crate::util::isize_to_hwnd(m.hwnd);
            IsWindow(Some(h)).as_bool() && IsIconic(h).as_bool()
        })
    });
    // A window without a minimize button may have stayed when the others went.
    let stayed = |h: &HWND| {
        let style = unsafe { GetWindowLongPtrW(*h, GWL_STYLE) } as u32;
        style & WS_MINIMIZEBOX.0 == 0
            && SHOWN_DESKTOP.with(|s| s.borrow().iter().any(|m| m.hwnd == h.0 as isize))
    };
    if pending && app_windows().iter().all(stayed) {
        restore_all();
    } else {
        minimize_all();
    }
}

// ---------- Run dialog ----------

type RunFileDlgFn = unsafe extern "system" fn(HWND, HICON, PCWSTR, PCWSTR, PCWSTR, u32) -> i32;

/// Windows' own Run dialog (shell32 RunFileDlg, ordinal 61), on its own thread
/// since it runs until closed.
pub fn run_dialog() {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(m) = LoadLibraryW(w!("shell32.dll")) else {
            return;
        };
        let Some(f) = GetProcAddress(m, windows::core::PCSTR(61 as *const u8)) else {
            tracing::error!("RunFileDlg not found");
            return;
        };
        let f: RunFileDlgFn = std::mem::transmute(f);
        f(
            HWND::default(),
            HICON::default(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        // Closed, and what was typed is started.
        crate::startwin::run_box_closed();
    });
}

// ---------- Volume and media keys ----------

const HSHELL_APPCOMMAND: u32 = 12;

/// A key no app handled (DefWindowProc passes it to the shell). Returns true
/// when Beckon acted on it.
pub fn on_shell_hook(code: u32, lparam: LPARAM) -> bool {
    if code != HSHELL_APPCOMMAND {
        return false;
    }
    let cmd = ((lparam.0 as u32 >> 16) & 0x0FFF) as u16;
    match cmd {
        8 => crate::osd::key(crate::osd::Key::Mute), // APPCOMMAND_VOLUME_MUTE
        9 => crate::osd::key(crate::osd::Key::Down),
        10 => crate::osd::key(crate::osd::Key::Up),
        11 => crate::media::command_from_key(crate::media::Cmd::Next),
        12 => crate::media::command_from_key(crate::media::Cmd::Previous),
        14 | 46 | 47 => crate::media::command_from_key(crate::media::Cmd::PlayPause),
        _ => return false,
    }
    true
}

// ---------- Win+PrtScn ----------

/// Saves the whole screen to Pictures\Screenshots, as Windows does.
fn screenshot() -> windows::core::Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let _ = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
        SelectObject(mem, old);
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }

        let dir = SHGetKnownFolderPath(&FOLDERID_Screenshots, KF_FLAG_CREATE, None)?;
        let dir_s = dir.to_string().unwrap_or_default();
        CoTaskMemFree(Some(dir.0 as *const _));
        let mut n = 1;
        let path = loop {
            let p = format!("{dir_s}\\Screenshot {}.png", stamp(n));
            if !std::path::Path::new(&p).exists() {
                break p;
            }
            n += 1;
        };

        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path.as_str()), GENERIC_WRITE_ACCESS)?;
        let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        enc.Initialize(&stream.cast::<IStream>()?, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.ok_or_else(windows::core::Error::empty)?;
        frame.Initialize(None)?;
        frame.SetSize(w as u32, h as u32)?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WritePixels(h as u32, (w * 4) as u32, &pixels)?;
        frame.Commit()?;
        enc.Commit()?;
        tracing::info!(%path, "screenshot saved");
        Ok(())
    }
}

const GENERIC_WRITE_ACCESS: u32 = 0x4000_0000;

/// "2026-12-17 221530" plus a counter for several in one second.
fn stamp(n: u32) -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let base = format!(
        "{:04}-{:02}-{:02} {:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    if n == 1 {
        base
    } else {
        format!("{base} ({n})")
    }
}

#[cfg(test)]
mod tests {
    use super::{forget_returned, remember, Minimized};

    fn list(hwnds: &[isize]) -> Vec<Minimized> {
        let one = |h: &isize| Minimized {
            hwnd: *h,
            gone: false,
        };
        hwnds.iter().map(one).collect()
    }

    #[test]
    fn pressing_again_forgets_no_window() {
        // Nothing left to minimize: the first ones still come back.
        assert_eq!(remember(vec![], list(&[1, 2]), |_| true), list(&[1, 2]));
        // A new one goes first; one opened by hand meanwhile is dropped.
        assert_eq!(
            remember(list(&[3]), list(&[1, 2, 3]), |h| h != 2),
            list(&[3, 1])
        );
    }

    #[test]
    fn a_window_brought_back_is_forgotten() {
        let mut l = list(&[1, 2]);
        // Not minimized yet: nothing is forgotten.
        forget_returned(&mut l, |_| false);
        assert_eq!(l.len(), 2);
        forget_returned(&mut l, |h| h == 1);
        // 1 was opened by hand; 2 never went.
        forget_returned(&mut l, |_| false);
        assert_eq!(l, list(&[2]));
    }
}
