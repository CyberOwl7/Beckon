//! Live window previews over task buttons, drawn by DWM.
//!
//! Hovering a task button for a moment shows a small window above it with the
//! window's title, a close button and a live thumbnail. Moving between task
//! buttons swaps the preview at once. The preview stays while the pointer is
//! on it; click it to switch to the window, middle-click or the X to close it.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::RectF;
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Preview";
const TIMER_SHOW: usize = 1;
const TIMER_HIDE: usize = 2;
const SHOW_DELAY: u32 = 400;
const HIDE_DELAY: u32 = 250;
const WM_MOUSELEAVE: u32 = 0x02A3;
const PAD: f32 = 8.0;
const TITLE_H: f32 = 28.0;
const MAX_W: f32 = 260.0;
const MAX_H: f32 = 160.0;

struct Preview {
    popup: Popup,
    /// The window shown, if visible.
    shown: Option<HWND>,
    /// The window to show when the delay ends, with where and how.
    pending: Option<(HWND, POINT, bool, Theme)>,
    thumb: isize,
    title: String,
    close: RectF,
    hover_close: bool,
    tracking: bool,
}

thread_local! {
    static PREVIEW: RefCell<Option<Preview>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    PREVIEW.with(|p| p.try_borrow_mut().ok()?.as_mut().map(f))
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|p| p.popup.hwnd) {
        return Some(h);
    }
    trayui::register(CLASS, Some(wndproc)).ok()?;
    let hwnd = trayui::create(CLASS, WS_EX_NOACTIVATE).ok()?;
    let popup = Popup {
        hwnd,
        surface: None,
        dpi: 96,
        size: (1, 1),
        theme: Theme::current(crate::config::ThemeMode::System, false),
    };
    PREVIEW.with(|p| {
        *p.borrow_mut() = Some(Preview {
            popup,
            shown: None,
            pending: None,
            thumb: 0,
            title: String::new(),
            close: RectF::default(),
            hover_close: false,
            tracking: false,
        })
    });
    Some(hwnd)
}

/// The pointer is over the task button for `target`; `anchor` is the button's
/// outer edge center in screen pixels.
pub fn hover(target: HWND, anchor: POINT, above: bool, theme: Theme) {
    let Some(hwnd) = ensure() else { return };
    let showing = with(|p| {
        p.pending = Some((target, anchor, above, theme));
        p.shown
    })
    .flatten();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_HIDE);
        match showing {
            Some(h) if h == target => {}
            // One preview is up already: swap without waiting.
            Some(_) => show_pending(),
            None => {
                SetTimer(Some(hwnd), TIMER_SHOW, SHOW_DELAY, None);
            }
        }
    }
}

/// The pointer left the task buttons. The preview closes unless it moves onto it.
pub fn leave() {
    let Some(hwnd) = with(|p| {
        p.pending = None;
        p.popup.hwnd
    }) else {
        return;
    };
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_SHOW);
        SetTimer(Some(hwnd), TIMER_HIDE, HIDE_DELAY, None);
    }
}

pub fn is_visible() -> bool {
    with(|p| p.shown.is_some()).unwrap_or(false)
}

/// Closes the preview now.
pub fn hide() {
    with(|p| {
        p.pending = None;
        p.shown = None;
        if p.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(p.thumb);
            }
            p.thumb = 0;
        }
        unsafe {
            let _ = KillTimer(Some(p.popup.hwnd), TIMER_SHOW);
            let _ = KillTimer(Some(p.popup.hwnd), TIMER_HIDE);
            let _ = ShowWindow(p.popup.hwnd, SW_HIDE);
        }
    });
}

fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn show_pending() {
    let Some((target, anchor, above, theme)) = with(|p| p.pending.take()).flatten() else {
        return;
    };
    if !unsafe { IsWindow(Some(target)).as_bool() } {
        hide();
        return;
    }
    let (_, dpi) = trayui::monitor_at(anchor);
    let s = dpi as f32 / 96.0;
    let shown = with(|p| {
        if p.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(p.thumb);
            }
            p.thumb = 0;
        }
        let thumb = unsafe { DwmRegisterThumbnail(p.popup.hwnd, target) }.unwrap_or(0);
        // Fit the window's size into the preview box.
        let src = if thumb != 0 {
            unsafe { DwmQueryThumbnailSourceSize(thumb) }.unwrap_or(SIZE { cx: 16, cy: 9 })
        } else {
            SIZE { cx: 16, cy: 9 }
        };
        let (sw, sh) = (src.cx.max(1) as f32, src.cy.max(1) as f32);
        let k = (MAX_W / sw).min(MAX_H / sh);
        let (tw, th) = ((sw * k).max(120.0), (sh * k).max(40.0));
        let wd = tw + 2.0 * PAD;
        let hd = TITLE_H + th + PAD;
        let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
        p.popup.dpi = dpi;
        p.popup.size = (w, h);
        p.popup.theme = theme;
        p.thumb = thumb;
        p.shown = Some(target);
        p.title = title_of(target);
        p.close = RectF::new(wd - PAD - 24.0, 2.0, 24.0, 24.0);
        p.hover_close = false;
        trayui::place(
            p.popup.hwnd,
            anchor,
            above,
            w,
            h,
            (8.0 * s) as i32,
            SWP_SHOWWINDOW,
        );
        if thumb != 0 {
            let dest = RECT {
                left: (PAD * s).round() as i32,
                top: (TITLE_H * s).round() as i32,
                right: ((PAD + tw) * s).round() as i32,
                bottom: ((TITLE_H + th) * s).round() as i32,
            };
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: dest,
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
                ..Default::default()
            };
            let _ = unsafe { DwmUpdateThumbnailProperties(thumb, &props) };
        }
        true
    });
    if shown == Some(true) {
        paint();
    }
}

fn paint() {
    with(|p| {
        let (w, h) = p.popup.size;
        let s = p.popup.dpi as f32 / 96.0;
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        let theme = p.popup.theme;
        let title = p.title.clone();
        let close = p.close;
        let hover_close = p.hover_close;
        let target = p.shown;
        let dpi = p.popup.dpi;
        if let Some(surf) = trayui::ensure_surface(&mut p.popup) {
            surf.draw(dpi as f32, |pt| {
                let r = RectF::new(0.0, 0.0, wd, hd);
                pt.fill_round_rect(r, 8.0, trayui::panel(&theme));
                pt.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
                let mut tx = PAD + 2.0;
                if let Some(b) = target.and_then(crate::icons::for_window) {
                    pt.bitmap(&b, RectF::new(tx, (TITLE_H - 16.0) / 2.0, 16.0, 16.0), 1.0);
                    tx += 22.0;
                }
                pt.text(
                    &title,
                    RectF::new(tx, 0.0, close.x - tx - 4.0, TITLE_H),
                    12.0,
                    400,
                    false,
                    theme.text,
                );
                if hover_close {
                    pt.fill_round_rect(close, 4.0, crate::render::Rgba::hex(0xC42B1C, 1.0));
                }
                pt.glyph('\u{E8BB}', close, 10.0, theme.text);
            });
        }
    });
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    let s = with(|p| p.popup.dpi as f32 / 96.0)?;
    let x = (lparam.0 & 0xFFFF) as i16 as f32 / s;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / s;
    Some((x, y))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == TIMER_SHOW => {
            let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            show_pending();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            hide();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let _ = KillTimer(Some(hwnd), TIMER_HIDE);
            let changed = dip(lparam).and_then(|(x, y)| {
                with(|p| {
                    if !p.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        p.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let on = p.close.contains(x, y);
                    std::mem::replace(&mut p.hover_close, on) != on
                })
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.tracking = false;
                p.hover_close = false;
            });
            leave();
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let on_close = dip(lparam)
                .and_then(|(x, y)| with(|p| p.close.contains(x, y)))
                .unwrap_or(false);
            let target = with(|p| p.shown).flatten();
            hide();
            if let Some(t) = target {
                if on_close || msg == WM_MBUTTONUP {
                    crate::winlist::close(t);
                } else {
                    crate::winlist::activate(t);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
