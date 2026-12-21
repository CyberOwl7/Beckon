//! Beckon's volume pop-up, in place of Windows' own.
//!
//! The keyboard hook keeps the volume keys from Windows (so its pop-up never
//! shows) and sends them here: the volume changes in 2% steps and a small pill
//! appears above the bar on the monitor in use. It also shows when the volume
//! changes elsewhere (a headset's buttons, another app), found by checking the
//! default output a few times a second, but not for Beckon's own changes (the
//! mixer, the bar's slider). Click the speaker to mute, drag or scroll the
//! slider; it fades after a moment unless the pointer is on it.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::RectF;
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.VolumeOsd";
const TIMER_HIDE: usize = 1;
const TIMER_POLL: usize = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// How long the pop-up stays after the last change.
const STAY_MS: u32 = 1500;
/// How often the volume is checked for changes made elsewhere.
const POLL_MS: u32 = 400;
/// Changes within this long after Beckon changed the volume itself are ours.
const OWN_CHANGE: Duration = Duration::from_millis(900);
const W: f32 = 300.0;
const H: f32 = 56.0;
/// Volume key steps, like Windows.
const STEP: i32 = 2;

/// The volume keys (sent by the keyboard hook).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Up,
    Down,
    Mute,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    Mute,
    Slider,
}

struct Osd {
    popup: Popup,
    visible: bool,
    hover: Option<Part>,
    dragging: bool,
    tracking: bool,
    /// Volume and mute as last seen, to spot outside changes.
    last: Option<(u32, bool)>,
    /// Output device name, and when it was read.
    device: Option<(String, Instant)>,
}

#[derive(Clone, Copy)]
struct Options {
    enabled: bool,
    theme: crate::config::ThemeMode,
}

thread_local! {
    static OSD: RefCell<Option<Osd>> = const { RefCell::new(None) };
    static OPTIONS: std::cell::Cell<Options> = const {
        std::cell::Cell::new(Options { enabled: false, theme: crate::config::ThemeMode::System })
    };
    static OWN: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Osd) -> R) -> Option<R> {
    OSD.with(|o| o.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Turns the pop-up on or off (off: the keys go back to Windows).
pub fn set_options(enabled: bool, theme: crate::config::ThemeMode) {
    OPTIONS.with(|o| o.set(Options { enabled, theme }));
    if enabled {
        if let Some(h) = ensure() {
            with(|o| o.last = current());
            // With audio change notifications there is nothing to poll.
            if !crate::audiowatch::live() {
                unsafe {
                    SetTimer(Some(h), TIMER_POLL, POLL_MS, None);
                }
            }
        }
    } else if let Some(h) = with(|o| o.popup.hwnd) {
        unsafe {
            let _ = KillTimer(Some(h), TIMER_POLL);
        }
        hide();
    }
}

/// Beckon changed the volume itself (mixer, bar slider): no pop-up for it.
pub fn note_own_change() {
    OWN.with(|c| c.set(Some(Instant::now())));
}

fn current() -> Option<(u32, bool)> {
    crate::system::volume_and_mute()
}

/// A volume key was pressed.
pub fn key(k: Key) {
    match k {
        Key::Up => crate::audio::nudge_master(STEP),
        Key::Down => crate::audio::nudge_master(-STEP),
        Key::Mute => crate::audio::toggle_master_mute(),
    }
    let now = current();
    with(|o| o.last = now);
    show();
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|o| o.popup.hwnd) {
        return Some(h);
    }
    let popup = Popup::create(
        CLASS,
        Some(wndproc),
        WS_EX_NOACTIVATE,
        Theme::current(crate::config::ThemeMode::System, false),
    )?;
    let hwnd = popup.hwnd;
    OSD.with(|o| {
        *o.borrow_mut() = Some(Osd {
            popup,
            visible: false,
            hover: None,
            dragging: false,
            tracking: false,
            last: None,
            device: None,
        })
    });
    Some(hwnd)
}

/// The monitor in use: the focused window's, else the pointer's.
fn anchor_monitor() -> POINT {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
    };
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            let m = MonitorFromWindow(fg, MONITOR_DEFAULTTONULL);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !m.is_invalid() && GetMonitorInfoW(m, &mut mi).as_bool() {
                let r = mi.rcMonitor;
                return POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                };
            }
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        pt
    }
}

fn show() {
    let Some(hwnd) = ensure() else { return };
    let at = anchor_monitor();
    // A game has the screen there: change the volume, show nothing.
    if crate::gamemode::active_at(at) {
        return;
    }
    let (work, dpi) = trayui::monitor_at(at);
    let s = dpi as f32 / 96.0;
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    // Above where the bar sits (bars may auto-hide, so not the work area's edge).
    let bar_room = (96.0 * s).round() as i32;
    let x = (work.left + work.right - w) / 2;
    let y = work.bottom - bar_room - h;
    let fresh = with(|o| {
        o.popup.dpi = dpi;
        o.popup.size = (w, h);
        o.popup.theme = Theme::current(OPTIONS.with(|c| c.get().theme), false);
        let stale = o
            .device
            .as_ref()
            .is_none_or(|(_, t)| t.elapsed() > Duration::from_secs(5));
        o.visible = true;
        stale
    })
    .unwrap_or(false);
    if fresh {
        let name = crate::audio::endpoints(false)
            .into_iter()
            .find(|e| e.default)
            .map(|e| e.name)
            .unwrap_or_default();
        with(|o| o.device = Some((name, Instant::now())));
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(Some(hwnd), TIMER_HIDE, STAY_MS, None);
    }
    paint();
}

pub fn hide() {
    crate::app::schedule_trim();
    with(|o| {
        o.visible = false;
        o.hover = None;
        o.dragging = false;
        unsafe {
            let _ = KillTimer(Some(o.popup.hwnd), TIMER_HIDE);
            let _ = ShowWindow(o.popup.hwnd, SW_HIDE);
        }
    });
}

fn parts() -> (RectF, RectF) {
    let mute = RectF::new(10.0, (H - 36.0) / 2.0, 36.0, 36.0);
    let slider = RectF::new(54.0, 22.0, W - 54.0 - 52.0, 26.0);
    (mute, slider)
}

fn track(slider: RectF) -> RectF {
    RectF::new(
        slider.x + 6.0,
        slider.y + slider.h / 2.0 - 2.0,
        slider.w - 12.0,
        4.0,
    )
}

fn part_at(x: f32, y: f32) -> Option<Part> {
    let (m, s) = parts();
    if m.contains(x, y) {
        Some(Part::Mute)
    } else if s.contains(x, y) {
        Some(Part::Slider)
    } else {
        None
    }
}

fn set_from_x(x: f32) {
    let t = track(parts().1);
    let v = (((x - t.x) / t.w).clamp(0.0, 1.0) * 100.0).round() as u32;
    crate::system::set_volume(v);
    crate::audio::forget_cached();
    let now = current();
    with(|o| o.last = now);
}

fn paint() {
    let (vol, muted) = current().unwrap_or((0, false));
    with(|o| {
        if !o.visible {
            return;
        }
        let theme = o.popup.theme;
        let dpi = o.popup.dpi;
        let hover = o.hover;
        let name = o
            .device
            .as_ref()
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        if let Some(surf) = o.popup.surface() {
            surf.draw(dpi as f32, |p| {
                let r = RectF::new(0.0, 0.0, W, H);
                p.fill_round_rect(r, 10.0, trayui::panel(&theme));
                p.stroke_round_rect(r, 10.0, theme.bar_border, 1.0);
                let (mr, sr) = parts();
                if hover == Some(Part::Mute) {
                    p.fill_round_rect(mr, 6.0, theme.hover);
                }
                let color = if muted { theme.text_dim } else { theme.text };
                p.glyph(crate::audio::glyph(vol, muted), mr, 16.0, color);
                p.text(
                    &name,
                    RectF::new(sr.x + 6.0, 6.0, W - sr.x - 16.0, 16.0),
                    11.0,
                    400,
                    false,
                    theme.text_dim,
                );
                let t = track(sr);
                let k = vol as f32 / 100.0;
                p.fill_round_rect(t, 2.0, theme.text_dim.fade(0.3));
                let fill = if muted { theme.text_dim } else { theme.accent };
                p.fill_round_rect(RectF::new(t.x, t.y, t.w * k, t.h), 2.0, fill);
                let kr = if hover == Some(Part::Slider) {
                    8.0
                } else {
                    7.0
                };
                p.fill_circle(t.x + t.w * k, t.y + t.h / 2.0, kr, fill);
                let pct = if muted {
                    "Muted".to_string()
                } else {
                    vol.to_string()
                };
                p.text(
                    &pct,
                    RectF::new(W - 50.0, sr.y, 44.0, sr.h),
                    13.0,
                    600,
                    true,
                    theme.text,
                );
            });
        }
    });
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    with(|o| o.popup.dip(lparam))
}

/// Checks for volume changes made outside Beckon.
/// The volume or mute may have changed (audio change notification).
pub fn on_audio_changed() {
    poll();
}

fn poll() {
    if !OPTIONS.with(|o| o.get().enabled) {
        return;
    }
    let Some(now) = current() else { return };
    let last = with(|o| o.last.replace(now)).flatten();
    let own = OWN
        .with(|c| c.get())
        .is_some_and(|t| t.elapsed() < OWN_CHANGE);
    if last.is_some_and(|l| l != now) && !own {
        show();
    } else if with(|o| o.visible) == Some(true) && last != Some(now) {
        paint();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == TIMER_POLL => {
            let _probe = crate::stats::probe("volume pop-up poll");
            poll();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            // Stay while the pointer is on it or the slider is held.
            let keep = with(|o| o.hover.is_some() || o.dragging || o.tracking) == Some(true);
            if !keep {
                hide();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let _ = KillTimer(Some(hwnd), TIMER_HIDE);
            if let Some((x, y)) = dip(lparam) {
                if with(|o| o.dragging) == Some(true) {
                    set_from_x(x);
                    paint();
                    return LRESULT(0);
                }
                let changed = with(|o| {
                    if !o.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        o.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let h = part_at(x, y);
                    std::mem::replace(&mut o.hover, h) != h
                });
                if changed == Some(true) {
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if with(|o| o.dragging) != Some(true) {
                with(|o| {
                    o.tracking = false;
                    o.hover = None;
                });
                SetTimer(Some(hwnd), TIMER_HIDE, STAY_MS, None);
                paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip(lparam) {
                if part_at(x, y) == Some(Part::Slider) {
                    with(|o| o.dragging = true);
                    SetCapture(hwnd);
                    set_from_x(x);
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if with(|o| std::mem::take(&mut o.dragging)) == Some(true) {
                let _ = ReleaseCapture();
                // The pointer may have left during the drag, when leaving is
                // ignored: without this the pill stayed up until the pointer
                // came back to it and left again.
                let mut pt = POINT::default();
                let mut rc = RECT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = GetWindowRect(hwnd, &mut rc);
                let inside =
                    pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom;
                // Leave tracking was used up during the drag: arm it again
                // while the pointer is still on the pill.
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let armed = inside && TrackMouseEvent(&mut tme).is_ok();
                with(|o| {
                    o.tracking = armed;
                    if !armed {
                        o.hover = None;
                    }
                });
                if !armed {
                    SetTimer(Some(hwnd), TIMER_HIDE, STAY_MS, None);
                    paint();
                }
                return LRESULT(0);
            }
            if let Some((x, y)) = dip(lparam) {
                if part_at(x, y) == Some(Part::Mute) {
                    crate::audio::toggle_master_mute();
                    let now = current();
                    with(|o| o.last = now);
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = crate::util::wheel_delta(wparam);
            crate::audio::nudge_master(if delta > 0 { STEP } else { -STEP });
            let now = current();
            with(|o| o.last = now);
            paint();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden popup's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|o| o.popup.trim());
}
