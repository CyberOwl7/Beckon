//! Window snapshots for previews.
//!
//! Windows only draws live previews (DWM thumbnails) of windows it is
//! rendering: minimized windows, windows on another virtual desktop and some
//! GPU-heavy apps come out empty. Beckon keeps a small picture of each window,
//! taken while it is visible (when it loses the focus, and every few seconds
//! while it has it), and shows that instead. Pictures are kept in memory only,
//! capped in size and count, and never written to disk.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible,
};

/// Longest side of a kept picture, in pixels.
const MAX_W: i32 = 480;
const MAX_H: i32 = 320;
/// At most this many pictures (about 600 KB each at most).
const MAX_COUNT: usize = 24;
/// A window is pictured at most this often.
const MIN_GAP: Duration = Duration::from_secs(3);
/// A newly focused window is pictured this long after it gets the focus.
const AFTER_FOCUS: Duration = Duration::from_millis(1000);
/// Not again if its picture is newer than this: another one is taken when it
/// loses the focus. (A picture has the window draw itself whole: 5 ms each,
/// once Beckon's biggest single cost.)
const FOCUS_GAP: Duration = Duration::from_secs(60);
/// A window whose live preview comes up isn't pictured again this soon: with
/// the pointer going along the bar, that was most of what Beckon used.
const PREVIEW_GAP: Duration = Duration::from_secs(30);
/// PW_RENDERFULLCONTENT: DirectX and other GPU content too.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

pub struct Snap {
    /// Top-down BGRA, opaque.
    pub bgra: Arc<Vec<u8>>,
    pub w: u32,
    pub h: u32,
    pub seq: u64,
    taken: Instant,
}

static ENABLED: AtomicBool = AtomicBool::new(true);
static SEQ: AtomicU64 = AtomicU64::new(1);

/// How many pictures are kept, and their size in KB.
pub fn count() -> (usize, usize) {
    store().lock().map_or((0, 0), |s| {
        (
            s.len(),
            s.values().map(|v| v.bgra.len()).sum::<usize>() / 1024,
        )
    })
}

fn store() -> &'static Mutex<HashMap<isize, Snap>> {
    static S: OnceLock<Mutex<HashMap<isize, Snap>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// When each window was last pictured, also if nothing useful came out.
fn tried() -> &'static Mutex<HashMap<isize, Instant>> {
    static T: OnceLock<Mutex<HashMap<isize, Instant>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tried_within(h: isize, gap: Duration) -> bool {
    tried()
        .lock()
        .is_ok_and(|t| t.get(&h).is_some_and(|at| at.elapsed() < gap))
}

/// A capture request: window and when to take it.
type Job = (isize, Instant);

fn worker() -> &'static Mutex<Option<Sender<Job>>> {
    static W: OnceLock<Mutex<Option<Sender<Job>>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(None))
}

/// Drops the pictures of windows that were closed.
pub fn prune() {
    if let Ok(mut t) = tried().lock() {
        t.retain(|k, _| unsafe { IsWindow(Some(HWND(*k as *mut _))).as_bool() });
    }
    if let Ok(mut s) = store().lock() {
        s.retain(|k, _| unsafe { IsWindow(Some(HWND(*k as *mut _))).as_bool() });
    }
}

/// Snapshots on or off (off forgets every picture).
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    if on {
        start();
    } else {
        if let Ok(mut s) = store().lock() {
            s.clear();
        }
        if let Ok(mut t) = tried().lock() {
            t.clear();
        }
    }
}

fn start() {
    let Ok(mut w) = worker().lock() else { return };
    if w.is_some() {
        return;
    }
    let (tx, rx) = channel::<Job>();
    let spawned = std::thread::Builder::new()
        .name("beckon-snapshots".into())
        .spawn(move || {
            let own = std::process::id();
            let mut pending: Vec<Job> = Vec::new();
            // Pictures are taken only when asked (focus changes), never on a
            // timer: with nothing pending the thread sleeps until a request.
            loop {
                if !ENABLED.load(Ordering::Relaxed) {
                    pending.clear();
                }
                let next_due = pending.iter().map(|(_, d)| *d).min();
                let got = match next_due {
                    None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(d) => rx.recv_timeout(d.saturating_duration_since(Instant::now())),
                };
                match got {
                    Ok(job) => {
                        if ENABLED.load(Ordering::Relaxed) {
                            pending.push(job);
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                let now = Instant::now();
                let (due, later): (Vec<Job>, Vec<Job>) =
                    pending.drain(..).partition(|(_, d)| *d <= now);
                pending = later;
                // Never interrupt a full-screen game for a picture.
                if full_screen_busy() {
                    continue;
                }
                for (h, _) in due {
                    capture(h, own);
                }
            }
        });
    if spawned.is_ok() {
        *w = Some(tx);
    }
}

/// Asks for a fresh picture of `hwnd` (taken on the snapshot thread).
pub fn request(hwnd: HWND) {
    request_at(hwnd, Instant::now());
}

/// The live preview of `hwnd` came up: asks for a picture unless there was one
/// lately. A window that is about to be minimized gets a fresh one anyway,
/// when it loses the focus or its menu opens.
pub fn on_preview(hwnd: HWND) {
    if !tried_within(hwnd.0 as isize, PREVIEW_GAP) {
        request(hwnd);
    }
}

fn request_at(hwnd: HWND, at: Instant) {
    if !ENABLED.load(Ordering::Relaxed) || hwnd.is_invalid() {
        return;
    }
    if let Ok(w) = worker().lock() {
        if let Some(tx) = w.as_ref() {
            let _ = tx.send((hwnd.0 as isize, at));
        }
    }
}

thread_local! {
    static LAST_FG: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// The focus moved to `hwnd`: picture the window that had it, while it is still drawn.
pub fn on_foreground(hwnd: HWND) {
    let prev = LAST_FG.with(|c| c.replace(hwnd.0 as isize));
    if prev != 0 && prev != hwnd.0 as isize {
        request(windows::Win32::Foundation::HWND(prev as *mut _));
    }
    // And the new one once it has drawn itself, so it has a picture even if
    // it is minimized soon (a minimized window can't be pictured).
    let recent = store().lock().is_ok_and(|s| {
        s.get(&(hwnd.0 as isize))
            .is_some_and(|x| x.taken.elapsed() < FOCUS_GAP)
    });
    if !recent {
        request_at(hwnd, Instant::now() + AFTER_FOCUS);
    }
}

/// A full-screen Direct3D app or a presentation has the screen.
fn full_screen_busy() -> bool {
    use windows::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };
    matches!(
        unsafe { SHQueryUserNotificationState() },
        Ok(QUNS_RUNNING_D3D_FULL_SCREEN) | Ok(QUNS_PRESENTATION_MODE)
    )
}

fn cloaked(hwnd: HWND) -> bool {
    let mut v = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut v as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && v != 0
    }
}

fn capture(h: isize, own_pid: u32) {
    let _probe = crate::stats::probe("window picture");
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let hwnd = HWND(h as *mut _);
    unsafe {
        if hwnd.is_invalid()
            || !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || IsHungAppWindow(hwnd).as_bool()
            || cloaked(hwnd)
        {
            return;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid || pid == 0 {
            return;
        }
    }
    let recent = store()
        .lock()
        .ok()
        .and_then(|s| s.get(&h).map(|x| x.taken.elapsed() < MIN_GAP))
        .unwrap_or(false);
    if recent {
        return;
    }
    if let Ok(mut t) = tried().lock() {
        t.insert(h, Instant::now());
    }
    let Some((bgra, w, h_px)) = (unsafe { grab(hwnd) }) else {
        return;
    };
    if looks_blank(&bgra) {
        // A black or empty picture is worse than an older real one.
        return;
    }
    if let Ok(mut s) = store().lock() {
        // Turned off while this picture was taken: keep nothing.
        if !ENABLED.load(Ordering::Relaxed) {
            s.clear();
            return;
        }
        s.retain(|k, _| unsafe { IsWindow(Some(HWND(*k as *mut _))).as_bool() });
        s.insert(
            h,
            Snap {
                bgra: Arc::new(bgra),
                w,
                h: h_px,
                seq: SEQ.fetch_add(1, Ordering::Relaxed),
                taken: Instant::now(),
            },
        );
        while s.len() > MAX_COUNT {
            let Some(oldest) = s.iter().min_by_key(|(_, v)| v.taken).map(|(k, _)| *k) else {
                break;
            };
            s.remove(&oldest);
        }
    }
}

/// True when nearly every sampled pixel is the same (all black, all white).
fn looks_blank(bgra: &[u8]) -> bool {
    let px = bgra.len() / 4;
    if px == 0 {
        return true;
    }
    let step = (px / 997).max(1);
    let first = &bgra[0..3];
    let mut same = 0usize;
    let mut n = 0usize;
    for i in (0..px).step_by(step) {
        let p = &bgra[i * 4..i * 4 + 3];
        if p.iter().zip(first).all(|(a, b)| a.abs_diff(*b) < 6) {
            same += 1;
        }
        n += 1;
    }
    same * 100 >= n * 99
}

/// Renders the window into a bitmap and scales it down. Returns BGRA rows.
unsafe fn grab(hwnd: HWND) -> Option<(Vec<u8>, u32, u32)> {
    let mut wr = RECT::default();
    GetWindowRect(hwnd, &mut wr).ok()?;
    // The visible frame (without the invisible resize borders).
    let mut fr = RECT::default();
    let frame = DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut fr as *mut RECT as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .is_ok();
    let (fw, fh) = (wr.right - wr.left, wr.bottom - wr.top);
    if fw < 16 || fh < 16 || fw > 16384 || fh > 16384 {
        return None;
    }
    let (ox, oy, cw, ch) = if frame && fr.right > fr.left && fr.bottom > fr.top {
        (
            (fr.left - wr.left).max(0),
            (fr.top - wr.top).max(0),
            (fr.right - fr.left).min(fw),
            (fr.bottom - fr.top).min(fh),
        )
    } else {
        (0, 0, fw, fh)
    };
    let k = (MAX_W as f32 / cw as f32)
        .min(MAX_H as f32 / ch as f32)
        .min(1.0);
    let (tw, th) = (
        ((cw as f32 * k).round() as i32).max(1),
        ((ch as f32 * k).round() as i32).max(1),
    );

    let screen = GetDC(None);
    let full_dc = CreateCompatibleDC(Some(screen));
    let full = CreateCompatibleBitmap(screen, fw, fh);
    let small_dc = CreateCompatibleDC(Some(screen));
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: tw,
            biHeight: -th,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let small = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok();
    let mut out = None;
    if let (Some(small), false) = (small, full.is_invalid()) {
        let old_full = SelectObject(full_dc, full.into());
        let old_small = SelectObject(small_dc, small.into());
        if PrintWindow(hwnd, full_dc, PW_RENDERFULLCONTENT).as_bool() {
            SetStretchBltMode(small_dc, HALFTONE);
            let _ = SetBrushOrgEx(small_dc, 0, 0, None);
            if StretchBlt(
                small_dc,
                0,
                0,
                tw,
                th,
                Some(full_dc),
                ox,
                oy,
                cw,
                ch,
                SRCCOPY,
            )
            .as_bool()
            {
                let _ = GdiFlush();
                let len = (tw * th * 4) as usize;
                let mut v = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                for a in v.iter_mut().skip(3).step_by(4) {
                    *a = 255;
                }
                out = Some((v, tw as u32, th as u32));
            }
        }
        SelectObject(full_dc, old_full);
        SelectObject(small_dc, old_small);
        let _ = DeleteObject(small.into());
    } else if let Some(small) = small {
        // The full-size bitmap could not be made (Windows is short of
        // graphics memory): the small one must not be left behind.
        let _ = DeleteObject(small.into());
    }
    if !full.is_invalid() {
        let _ = DeleteObject(full.into());
    }
    let _ = DeleteDC(full_dc);
    let _ = DeleteDC(small_dc);
    ReleaseDC(None, screen);
    out
}

/// A window's size when not minimized (for a minimized window's preview).
pub fn normal_size(hwnd: HWND) -> Option<(i32, i32)> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut wp).ok()? };
    let r = wp.rcNormalPosition;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (w > 0 && h > 0).then_some((w, h))
}

/// The saved picture's size, if there is one.
pub fn size_of(hwnd: HWND) -> Option<(u32, u32)> {
    store()
        .lock()
        .ok()
        .and_then(|s| s.get(&(hwnd.0 as isize)).map(|x| (x.w, x.h)))
}

thread_local! {
    /// Direct2D bitmaps made from pictures: (gfx, seq, bitmap) per window.
    static BITMAPS: std::cell::RefCell<HashMap<isize, (usize, u64, ID2D1Bitmap)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// The saved picture of `hwnd` as a bitmap to draw, with its pixel size.
pub fn bitmap(hwnd: HWND) -> Option<(ID2D1Bitmap, f32, f32)> {
    let key = hwnd.0 as isize;
    let (bgra, w, h, seq) = {
        let s = store().lock().ok()?;
        let x = s.get(&key)?;
        (x.bgra.clone(), x.w, x.h, x.seq)
    };
    let gfx = crate::render::gfx()?;
    let gid = std::rc::Rc::as_ptr(&gfx) as usize;
    if let Some(b) = BITMAPS.with(|m| {
        m.borrow()
            .get(&key)
            .filter(|(g, sq, _)| *g == gid && *sq == seq)
            .map(|(_, _, b)| b.clone())
    }) {
        return Some((b, w as f32, h as f32));
    }
    let b = gfx.bitmap_from_bgra(w, h, &bgra)?;
    BITMAPS.with(|m| {
        let mut m = m.borrow_mut();
        m.retain(|k, _| store().lock().is_ok_and(|s| s.contains_key(k)));
        m.insert(key, (gid, seq, b.clone()));
    });
    Some((b, w as f32, h as f32))
}

/// Why a window can't show a live thumbnail, if it can't.
pub fn tag(hwnd: HWND) -> Option<&'static str> {
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool() } {
        Some("Minimized")
    } else if crate::vdesk::on_other_desktop(hwnd) {
        Some("Other desktop")
    } else {
        None
    }
}

/// Draws the saved picture of `hwnd` fitted into `r`; false when there is none.
pub fn draw(pt: &crate::render::Painter, hwnd: HWND, r: crate::render::RectF) -> bool {
    let Some((b, w, h)) = bitmap(hwnd) else {
        return false;
    };
    let k = (r.w / w).min(r.h / h);
    let (dw, dh) = (w * k, h * k);
    let d = crate::render::RectF::new(r.x + (r.w - dw) / 2.0, r.y + (r.h - dh) / 2.0, dw, dh);
    pt.bitmap(&b, d, 1.0);
    true
}

/// A small dark label in the top-left corner of `r`.
pub fn draw_tag(pt: &crate::render::Painter, text: &str, r: crate::render::RectF) {
    use crate::render::{RectF, Rgba};
    let tw = pt.measure(text, 11.0, 600) + 12.0;
    let pill = RectF::new(r.x + 4.0, r.y + 4.0, tw.min(r.w - 8.0).max(0.0), 18.0);
    pt.fill_round_rect(pill, 9.0, Rgba::hex(0x000000, 0.65));
    pt.text(text, pill, 11.0, 600, true, Rgba::hex(0xFFFFFF, 1.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_counts_as_pictured_for_a_while() {
        let h = 0x7FFF_0001;
        assert!(!tried_within(h, PREVIEW_GAP));
        tried().lock().unwrap().insert(h, Instant::now());
        assert!(tried_within(h, PREVIEW_GAP));
        assert!(!tried_within(h, Duration::ZERO));
        tried().lock().unwrap().remove(&h);
    }
}
