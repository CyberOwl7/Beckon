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

struct Cell {
    hwnd: HWND,
    title: String,
    /// The whole cell (title row + thumbnail), in DIPs.
    rect: RectF,
    close: RectF,
    thumb: isize,
    /// Where the thumbnail (or saved picture) goes, in DIPs.
    thumb_rect: RectF,
    /// "Minimized" / "Other desktop" when no live thumbnail can show.
    tag: Option<&'static str>,
}

struct Preview {
    popup: Popup,
    /// The windows shown, if visible.
    shown: Option<Vec<HWND>>,
    /// The windows to show when the delay ends, with where and how.
    pending: Option<(Vec<HWND>, POINT, bool, Theme)>,
    cells: Vec<Cell>,
    /// Hovered cell, and whether on its close button.
    hover: Option<(usize, bool)>,
    tracking: bool,
    /// Where the shown strip is anchored, and whether it opens above.
    anchor: POINT,
    above: bool,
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
            cells: Vec::new(),
            hover: None,
            tracking: false,
            anchor: POINT::default(),
            above: true,
        })
    });
    Some(hwnd)
}

/// The pointer is over a bar button with these windows (most recent first);
/// `anchor` is the button's outer edge center in screen pixels.
pub fn hover(targets: Vec<HWND>, anchor: POINT, above: bool, theme: Theme) {
    if targets.is_empty() {
        leave();
        return;
    }
    let Some(hwnd) = ensure() else { return };
    let showing = with(|p| {
        p.pending = Some((targets.clone(), anchor, above, theme));
        p.shown.clone()
    })
    .flatten();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_HIDE);
        match showing {
            Some(h) if h == targets => {
                with(|p| p.pending = None);
            }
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

fn drop_thumbs(p: &mut Preview) {
    for c in p.cells.drain(..) {
        if c.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(c.thumb);
            }
        }
    }
}

/// Closes the preview now.
pub fn hide() {
    with(|p| {
        p.pending = None;
        p.shown = None;
        p.hover = None;
        drop_thumbs(p);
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
    let Some((targets, anchor, above, theme)) = with(|p| p.pending.take()).flatten() else {
        return;
    };
    let targets: Vec<HWND> = targets
        .into_iter()
        .filter(|t| unsafe { IsWindow(Some(*t)).as_bool() })
        .collect();
    if targets.is_empty() {
        hide();
        return;
    }
    let (work, dpi) = trayui::monitor_at(anchor);
    let s = dpi as f32 / 96.0;
    // Shrink the cells when many windows would not fit across the screen.
    let room = (work.right - work.left) as f32 / s - 16.0;
    let n = targets.len() as f32;
    let k_fit = ((room - PAD) / n - PAD) / MAX_W;
    let scale = k_fit.clamp(0.45, 1.0);
    let (box_w, box_h) = (MAX_W * scale, MAX_H * scale);
    let shown = with(|p| {
        drop_thumbs(p);
        let mut cells = Vec::new();
        let mut x = PAD;
        let mut sizes = Vec::new();
        for t in &targets {
            let tag = crate::snapshot::tag(*t);
            let thumb = if tag.is_some() {
                0
            } else {
                crate::snapshot::request(*t);
                unsafe { DwmRegisterThumbnail(p.popup.hwnd, *t) }.unwrap_or(0)
            };
            let saved = crate::snapshot::size_of(*t).map(|(w, h)| SIZE {
                cx: w as i32,
                cy: h as i32,
            });
            let src = if thumb != 0 {
                unsafe { DwmQueryThumbnailSourceSize(thumb) }
                    .ok()
                    .or(saved)
                    .unwrap_or(SIZE { cx: 16, cy: 9 })
            } else {
                saved.unwrap_or(SIZE { cx: 16, cy: 9 })
            };
            let (sw, sh) = (src.cx.max(1) as f32, src.cy.max(1) as f32);
            let k = (box_w / sw).min(box_h / sh);
            let (tw, th) = ((sw * k).max(120.0 * scale), (sh * k).max(40.0));
            sizes.push((tw, th));
            let rect = RectF::new(x, 0.0, tw + 2.0 * PAD, TITLE_H + th + PAD);
            cells.push(Cell {
                hwnd: *t,
                title: title_of(*t),
                rect,
                close: RectF::new(rect.x + rect.w - PAD - 24.0, 2.0, 24.0, 24.0),
                thumb,
                thumb_rect: RectF::new(x + PAD, TITLE_H, tw, th),
                tag,
            });
            x += tw + 2.0 * PAD;
        }
        let hd = cells.iter().map(|c| c.rect.h).fold(0.0, f32::max);
        let wd = x;
        let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
        p.popup.dpi = dpi;
        p.popup.size = (w, h);
        p.popup.theme = theme;
        p.shown = Some(targets.clone());
        p.hover = None;
        p.anchor = anchor;
        p.above = above;
        trayui::place(
            p.popup.hwnd,
            anchor,
            above,
            w,
            h,
            (8.0 * s) as i32,
            SWP_SHOWWINDOW,
        );
        for (c, (tw, th)) in cells.iter_mut().zip(sizes) {
            c.rect.h = hd;
            if c.thumb == 0 {
                continue;
            }
            let dest = RECT {
                left: ((c.rect.x + PAD) * s).round() as i32,
                top: (TITLE_H * s).round() as i32,
                right: ((c.rect.x + PAD + tw) * s).round() as i32,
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
            let _ = unsafe { DwmUpdateThumbnailProperties(c.thumb, &props) };
        }
        p.cells = cells;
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
        let cells: Vec<(RectF, RectF, String, HWND, bool)> = p
            .cells
            .iter()
            .map(|c| (c.rect, c.close, c.title.clone(), c.hwnd, c.thumb == 0))
            .collect();
        let extra: Vec<(RectF, Option<&'static str>)> =
            p.cells.iter().map(|c| (c.thumb_rect, c.tag)).collect();
        let hover = p.hover;
        let active = crate::winlist::active();
        let dpi = p.popup.dpi;
        if let Some(surf) = trayui::ensure_surface(&mut p.popup) {
            surf.draw(dpi as f32, |pt| {
                let r = RectF::new(0.0, 0.0, wd, hd);
                pt.fill_round_rect(r, 8.0, trayui::panel(&theme));
                pt.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
                let many = cells.len() > 1;
                for (i, (cell, close, title, hwnd, no_thumb)) in cells.iter().enumerate() {
                    let hovered = hover.map(|(h, _)| h) == Some(i);
                    if many && hovered {
                        pt.fill_round_rect(cell.inset(2.0, 2.0), 6.0, theme.hover);
                    } else if many && active == Some(*hwnd) {
                        pt.fill_round_rect(cell.inset(2.0, 2.0), 6.0, theme.hover.fade(0.5));
                    }
                    let icon = crate::icons::for_window(*hwnd);
                    let mut tx = cell.x + PAD + 2.0;
                    if let Some(b) = &icon {
                        pt.bitmap(b, RectF::new(tx, (TITLE_H - 16.0) / 2.0, 16.0, 16.0), 1.0);
                        tx += 22.0;
                    }
                    pt.text(
                        title,
                        RectF::new(tx, 0.0, close.x - tx - 4.0, TITLE_H),
                        12.0,
                        400,
                        false,
                        theme.text,
                    );
                    if hover == Some((i, true)) {
                        pt.fill_round_rect(*close, 4.0, crate::render::Rgba::hex(0xC42B1C, 1.0));
                    }
                    if !many || hovered {
                        pt.glyph('\u{E8BB}', *close, 10.0, theme.text);
                    }
                    let (tr, tag) = extra[i];
                    // The saved picture sits under a live thumbnail too, so a
                    // window that draws nothing into DWM still shows something.
                    let pictured = crate::snapshot::draw(pt, *hwnd, tr);
                    if let (true, Some(tag)) = (pictured, tag) {
                        crate::snapshot::draw_tag(pt, tag, tr);
                    }
                    if *no_thumb && !pictured {
                        let b = RectF::new(
                            cell.x + PAD,
                            TITLE_H,
                            cell.w - 2.0 * PAD,
                            cell.h - TITLE_H - PAD,
                        );
                        pt.fill_round_rect(b, 6.0, theme.text_dim.fade(0.12));
                        if let Some(tag) = tag {
                            crate::snapshot::draw_tag(pt, tag, b);
                        }
                        let sz = 32.0f32.min(b.h - 4.0).max(12.0);
                        let ir = RectF::new(b.x + (b.w - sz) / 2.0, b.y + (b.h - sz) / 2.0, sz, sz);
                        if let Some(bm) = &icon {
                            pt.bitmap(bm, ir, 0.8);
                        }
                    }
                }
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
                    let on = p
                        .cells
                        .iter()
                        .position(|c| c.rect.contains(x, y))
                        .map(|i| (i, p.cells[i].close.contains(x, y)));
                    std::mem::replace(&mut p.hover, on) != on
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
                p.hover = None;
            });
            leave();
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let hit = dip(lparam)
                .and_then(|(x, y)| {
                    with(|p| {
                        p.cells
                            .iter()
                            .find(|c| c.rect.contains(x, y))
                            .map(|c| (c.hwnd, c.close.contains(x, y), p.cells.len()))
                    })
                })
                .flatten();
            let Some((target, on_close, n)) = hit else {
                return LRESULT(0);
            };
            if on_close || msg == WM_MBUTTONUP {
                crate::winlist::close(target);
                // With other windows left, keep the strip up without the closed one.
                let rest: Vec<HWND> = with(|p| p.shown.clone())
                    .flatten()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|h| *h != target)
                    .collect();
                if n > 1 && !rest.is_empty() {
                    let place = with(|p| (p.anchor, p.above, p.popup.theme));
                    hide();
                    if let Some((anchor, above, theme)) = place {
                        with(|p| p.pending = Some((rest, anchor, above, theme)));
                        show_pending();
                    }
                } else {
                    hide();
                }
            } else {
                hide();
                crate::winlist::activate(target);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
