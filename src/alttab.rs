//! Beckon's Alt+Tab: live previews of every open window, grouped by monitor.
//!
//! The keyboard hook (winkey.rs) keeps Alt+Tab from Windows and posts
//! WM_BECKON_ALTTAB with an `Op`. A quick Alt+Tab tap switches straight to the
//! previous window; holding Alt shows the switcher after a moment. Tab and
//! Shift+Tab step in most-recently-used order, the arrow keys move around the
//! grid, Delete closes the selected window, D flips between this desktop and
//! all desktops, Esc cancels, and releasing Alt (or Enter) switches. The mouse
//! works too: click a preview to switch, middle-click or its X to close it, and
//! turn the wheel to step like Tab.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::{RectF, Rgba};
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.AltTab";
/// Posted to the main window by the keyboard hook: wParam is an `Op`, lParam its argument.
pub const WM_BECKON_ALTTAB: u32 = WM_APP + 45;
const TIMER_SHOW: usize = 1;
/// A quick Alt+Tab tap switches without ever showing the switcher.
const SHOW_DELAY: u32 = 120;

const PAD: f32 = 16.0;
const CELL_W: f32 = 236.0;
const CELL_H: f32 = 170.0;
const GAP: f32 = 8.0;
const TITLE_H: f32 = 28.0;
const HEAD_H: f32 = 28.0;
const TOP_H: f32 = 36.0;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// Alt+Tab pressed (lParam 1 with Shift): start, or step if already running.
    Step = 1,
    /// Arrow key: lParam 0 left, 1 right, 2 up, 3 down.
    Move = 2,
    Commit = 3,
    Cancel = 4,
    CloseSelected = 5,
    ToggleDesktops = 6,
}

impl Op {
    pub fn from_wparam(v: usize) -> Option<Op> {
        Some(match v {
            1 => Op::Step,
            2 => Op::Move,
            3 => Op::Commit,
            4 => Op::Cancel,
            5 => Op::CloseSelected,
            6 => Op::ToggleDesktops,
            _ => return None,
        })
    }
}

struct Item {
    hwnd: HWND,
    title: String,
    /// Cell rect in DIPs.
    rect: RectF,
    thumb: isize,
    /// "Minimized" / "Other desktop" when no live thumbnail can show.
    tag: Option<&'static str>,
}

struct Switcher {
    popup: Popup,
    items: Vec<Item>,
    /// Item indices in most-recently-used order (Tab order).
    mru: Vec<usize>,
    sel: usize,
    hover: Option<usize>,
    hover_close: bool,
    /// Asked for WM_MOUSELEAVE.
    tracking: bool,
    /// Where the pointer was when the switcher came up: until it moves, what
    /// happens to be under it is not meant.
    came_at: POINT,
    active: bool,
    shown: bool,
    all_desktops: bool,
    /// Monitor headings: (text, rect in DIPs).
    heads: Vec<(String, RectF)>,
    /// The desktop filter chips: (this desktop, all desktops).
    chips: Option<(RectF, RectF)>,
    /// Work area of the monitor the switcher is on, in pixels.
    work: RECT,
    pictures: crate::panel::Pictures,
}

thread_local! {
    static SW: RefCell<Option<Switcher>> = const { RefCell::new(None) };
    static ALL_DEFAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn with<R>(f: impl FnOnce(&mut Switcher) -> R) -> Option<R> {
    SW.with(|p| p.try_borrow_mut().ok()?.as_mut().map(f))
}

/// "Show windows from all desktops" setting, used when the switcher opens.
pub fn set_all_desktops(on: bool) {
    ALL_DEFAULT.with(|c| c.set(on));
}

pub fn is_active() -> bool {
    with(|s| s.active).unwrap_or(false)
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|s| s.popup.hwnd) {
        return Some(h);
    }
    let popup = Popup::create(
        CLASS,
        Some(wndproc),
        WS_EX_NOACTIVATE,
        Theme::current(crate::bar::theme_mode(), false),
    )?;
    let hwnd = popup.hwnd;
    SW.with(|p| {
        *p.borrow_mut() = Some(Switcher {
            popup,
            items: Vec::new(),
            mru: Vec::new(),
            sel: 0,
            hover: None,
            hover_close: false,
            tracking: false,
            came_at: POINT::default(),
            active: false,
            shown: false,
            all_desktops: false,
            heads: Vec::new(),
            chips: None,
            work: RECT::default(),
            pictures: Default::default(),
        })
    });
    Some(hwnd)
}

/// Handles a message from the keyboard hook.
pub fn handle(op: Op, arg: isize) {
    match op {
        Op::Step => {
            if is_active() {
                step(arg != 0);
            } else {
                start(arg != 0);
            }
        }
        Op::Move => move_sel(arg),
        Op::Commit => commit(),
        Op::Cancel => cancel(),
        Op::CloseSelected => close_selected(),
        Op::ToggleDesktops => {
            let all = with(|s| !s.all_desktops).unwrap_or(false);
            let keep = selected();
            build(all, keep);
            if with(|s| s.shown).unwrap_or(false) {
                show();
            }
        }
    }
}

fn selected() -> Option<HWND> {
    with(|s| s.items.get(s.sel).map(|i| i.hwnd)).flatten()
}

fn start(back: bool) {
    let Some(hwnd) = ensure() else { return };
    let all = ALL_DEFAULT.with(|c| c.get());
    with(|s| {
        s.active = true;
        s.shown = false;
        s.hover = None;
    });
    build(all, None);
    let n = with(|s| s.items.len()).unwrap_or(0);
    if n == 0 {
        with(|s| s.active = false);
        crate::winkey::end_alt_tab();
        return;
    }
    // Start on the previous window (or the last one with Shift): the second,
    // unless the first is not in front either (the desktop is, say).
    let fg = unsafe { GetForegroundWindow() };
    with(|s| {
        let all: Vec<HWND> = s.items.iter().map(|i| i.hwnd).collect();
        let in_front = crate::winlist::listed_for(fg, &all).is_some();
        let pos = if n == 1 || !(back || in_front) {
            0
        } else if back {
            n - 1
        } else {
            1
        };
        s.sel = s.mru[pos];
    });
    unsafe {
        SetTimer(Some(hwnd), TIMER_SHOW, SHOW_DELAY, None);
    }
}

fn step(back: bool) {
    with(|s| {
        let n = s.mru.len();
        if n == 0 {
            return;
        }
        let pos = s.mru.iter().position(|&i| i == s.sel).unwrap_or(0);
        let next = if back {
            (pos + n - 1) % n
        } else {
            (pos + 1) % n
        };
        s.sel = s.mru[next];
    });
    repaint();
}

/// The windows to list, most recently used first.
fn build(all: bool, keep: Option<HWND>) {
    let list = crate::winlist::switchable(all);
    let monitors = crate::monitors::all();
    let fg = unsafe { GetForegroundWindow() };
    // The switcher opens on the monitor of the window in front (else the pointer's).
    let mon = if fg.is_invalid() {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        }
    } else {
        unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) }
    };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dx, mut dy) = (96u32, 96u32);
    unsafe {
        let _ = GetMonitorInfoW(mon, &mut mi);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
    }
    let dpi = dx.max(96);
    let s = dpi as f32 / 96.0;
    let work = mi.rcWork;
    let max_w_full = (work.right - work.left) as f32 / s * 0.86;
    let max_h = (work.bottom - work.top) as f32 / s * 0.86;
    // Group by monitor number, keeping MRU order inside each group.
    let number_of = |m: isize| {
        monitors
            .iter()
            .find(|x| x.handle.0 as isize == m)
            .map_or(usize::MAX, |x| x.number)
    };
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by_key(|&i| (number_of(list[i].monitor.0 as isize), i));
    let groups_n = {
        let mut nums: Vec<usize> = list
            .iter()
            .map(|w| number_of(w.monitor.0 as isize))
            .collect();
        nums.sort();
        nums.dedup();
        nums.len()
    };
    let desktops = crate::vdesk::list().0.len();

    // Shrink the previews until every window fits on screen (no scrolling).
    let mut k = 1.0f32;
    let (items, heads, chips, at, wd, hd) = loop {
        let (cw, ch) = (CELL_W * k, CELL_H * k);
        let max_w = max_w_full.max(cw + 2.0 * PAD);
        let per_row = (((max_w - 2.0 * PAD + GAP) / (cw + GAP)).floor() as usize).max(1);
        let mut items: Vec<Item> = Vec::with_capacity(list.len());
        let mut heads = Vec::new();
        let mut y = PAD;
        let chips = (desktops > 1).then(|| {
            let a = RectF::new(PAD, y, 110.0, 26.0);
            let b = RectF::new(PAD + 116.0, y, 110.0, 26.0);
            (a, b)
        });
        if chips.is_some() {
            y += TOP_H;
        }
        let mut widest: f32 = 0.0;
        let mut last_mon = None;
        let mut col = 0usize;
        // Map from list index to item index, to fill `mru`.
        let mut at = vec![0usize; list.len()];
        for &li in &order {
            let w = &list[li];
            let num = number_of(w.monitor.0 as isize);
            if last_mon != Some(num) {
                if last_mon.is_some() {
                    y += ch + GAP;
                }
                if groups_n > 1 {
                    let text = if num == usize::MAX {
                        "Other".to_string()
                    } else {
                        format!("Monitor {num}")
                    };
                    heads.push((text, RectF::new(PAD, y, 200.0, HEAD_H)));
                    y += HEAD_H;
                }
                last_mon = Some(num);
                col = 0;
            } else if col == per_row {
                col = 0;
                y += ch + GAP;
            }
            let x = PAD + col as f32 * (cw + GAP);
            widest = widest.max(x + cw);
            at[li] = items.len();
            items.push(Item {
                hwnd: w.hwnd,
                title: w.title.clone(),
                rect: RectF::new(x, y, cw, ch),
                thumb: 0,
                tag: crate::snapshot::tag(w.hwnd),
            });
            col += 1;
        }
        let content_h = if items.is_empty() { y } else { y + ch };
        let wd = (widest + PAD).max(chips.map_or(0.0, |(_, b)| b.x + b.w + PAD));
        if content_h + PAD <= max_h || k <= 0.45 {
            let hd = (content_h + PAD).min(max_h.max(ch + 2.0 * PAD));
            break (items, heads, chips, at, wd, hd);
        }
        k *= 0.85;
    };
    let mru: Vec<usize> = (0..list.len()).map(|li| at[li]).collect();

    with(|sw| {
        for it in sw.items.drain(..) {
            if it.thumb != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(it.thumb);
                }
            }
        }
        sw.sel = keep
            .and_then(|h| items.iter().position(|i| i.hwnd == h))
            .or_else(|| mru.get(1).or(mru.first()).copied())
            .unwrap_or(0);
        sw.items = items;
        sw.mru = mru;
        sw.heads = heads;
        sw.chips = chips;
        sw.all_desktops = all;
        sw.work = work;
        sw.popup.dpi = dpi;
        sw.popup.size = ((wd * s).round() as i32, (hd * s).round() as i32);
        sw.popup.theme = Theme::current(crate::bar::theme_mode(), false);
    });
}

/// Shows (or re-shows after a change) the switcher with live thumbnails.
fn show() {
    with(|sw| {
        let (w, h) = sw.popup.size;
        let x = (sw.work.left + sw.work.right - w) / 2;
        let y = (sw.work.top + sw.work.bottom - h) / 2;
        unsafe {
            let _ = SetWindowPos(
                sw.popup.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE,
            );
        }
        let s = sw.popup.scale();
        let host = sw.popup.hwnd;
        if !sw.shown {
            sw.came_at = crate::util::pointer();
            sw.pictures.enter(host, crate::anim::TIP_MS);
        }
        for it in sw.items.iter_mut() {
            // A minimized window with no saved picture: Windows usually keeps
            // its last frame for previews, sized as the restored window.
            let minimized_unseen =
                it.tag == Some("Minimized") && crate::snapshot::size_of(it.hwnd).is_none();
            if it.thumb == 0 && (it.tag.is_none() || minimized_unseen) {
                it.thumb = unsafe { DwmRegisterThumbnail(host, it.hwnd) }.unwrap_or(0);
            }
            if it.thumb == 0 {
                continue;
            }
            let normal = minimized_unseen
                .then(|| crate::snapshot::normal_size(it.hwnd))
                .flatten()
                .map(|(w, h)| SIZE { cx: w, cy: h });
            let src = match normal {
                Some(n) => n,
                None => unsafe { DwmQueryThumbnailSourceSize(it.thumb) }
                    .unwrap_or(SIZE { cx: 16, cy: 9 }),
            };
            let b = thumb_box(it.rect);
            let (sw_, sh) = (src.cx.max(1) as f32, src.cy.max(1) as f32);
            let k = (b.w / sw_).min(b.h / sh);
            let (tw, th) = (sw_ * k, sh * k);
            let (tx, ty) = (b.x + (b.w - tw) / 2.0, b.y + (b.h - th) / 2.0);
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: (tx * s).round() as i32,
                    top: (ty * s).round() as i32,
                    right: ((tx + tw) * s).round() as i32,
                    bottom: ((ty + th) * s).round() as i32,
                },
                opacity: sw.pictures.opacity(),
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
                ..Default::default()
            };
            let _ = unsafe { DwmUpdateThumbnailProperties(it.thumb, &props) };
        }
        sw.shown = true;
    });
    paint();
    if let Some((hwnd, motion)) = with(|sw| (sw.popup.hwnd, sw.popup.motion())) {
        crate::panel::show(hwnd, SW_SHOWNOACTIVATE, motion, 0.0, crate::anim::TIP_MS);
    }
}

/// Where the thumbnail goes inside a cell.
fn thumb_box(cell: RectF) -> RectF {
    RectF::new(
        cell.x + 8.0,
        cell.y + TITLE_H,
        cell.w - 16.0,
        cell.h - TITLE_H - 8.0,
    )
}

fn close_rect(cell: RectF) -> RectF {
    RectF::new(cell.x + cell.w - 30.0, cell.y + 3.0, 24.0, 22.0)
}

pub fn repaint() {
    if with(|s| s.shown).unwrap_or(false) {
        paint();
    }
}

fn paint() {
    with(|sw| {
        let (w, h) = sw.popup.size;
        let s = sw.popup.scale();
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        let theme = sw.popup.theme;
        let dpi = sw.popup.dpi;
        let cells: Vec<(RectF, String, HWND, bool)> = sw
            .items
            .iter()
            .map(|i| (i.rect, i.title.clone(), i.hwnd, i.thumb == 0))
            .collect();
        let tags: Vec<Option<&'static str>> = sw.items.iter().map(|i| i.tag).collect();
        let sel = sw.sel;
        let hover = sw.hover;
        let hover_close = sw.hover_close;
        let heads = sw.heads.clone();
        let chips = sw.chips;
        let all = sw.all_desktops;
        if let Some(surf) = sw.popup.surface() {
            surf.draw(dpi as f32, |p| {
                let r = RectF::new(0.0, 0.0, wd, hd);
                p.fill_round_rect(r, 10.0, trayui::panel(&theme));
                p.stroke_round_rect(r, 10.0, theme.bar_border, 1.0);
                if let Some((a, b)) = chips {
                    for (rect, label, on) in [(a, "This desktop", !all), (b, "All desktops", all)] {
                        if on {
                            p.fill_round_rect(rect, 13.0, theme.accent.fade(0.25));
                            p.stroke_round_rect(rect, 13.0, theme.accent, 1.0);
                        } else {
                            p.stroke_round_rect(rect, 13.0, theme.bar_border, 1.0);
                        }
                        p.text(label, rect, 12.0, 400, true, theme.text);
                    }
                    p.text(
                        "D switches",
                        RectF::new(b.x + b.w + 12.0, b.y, 120.0, b.h),
                        11.0,
                        400,
                        false,
                        theme.text_dim,
                    );
                }
                for (text, rect) in &heads {
                    p.text(text, *rect, 12.0, 600, false, theme.text_dim);
                }
                for (i, (cell, title, hwnd, no_thumb)) in cells.iter().enumerate() {
                    if i == sel {
                        p.fill_round_rect(*cell, 8.0, theme.hover);
                        p.stroke_round_rect(*cell, 8.0, theme.accent, 2.0);
                    } else if hover == Some(i) {
                        p.fill_round_rect(*cell, 8.0, theme.hover.fade(0.6));
                    }
                    let icon = crate::icons::for_window(*hwnd, p.px(16.0));
                    let mut tx = cell.x + 10.0;
                    if let Some(b) = &icon {
                        p.bitmap(b, RectF::new(tx, cell.y + 6.0, 16.0, 16.0), 1.0);
                        tx += 22.0;
                    }
                    let cr = close_rect(*cell);
                    let show_close = i == sel || hover == Some(i);
                    let right = if show_close {
                        cr.x - 4.0
                    } else {
                        cell.x + cell.w - 8.0
                    };
                    p.text(
                        title,
                        RectF::new(tx, cell.y, right - tx, TITLE_H),
                        12.0,
                        400,
                        false,
                        theme.text,
                    );
                    if show_close {
                        if hover == Some(i) && hover_close {
                            p.fill_round_rect(cr, 4.0, Rgba::hex(0xC42B1C, 1.0));
                        }
                        p.glyph('\u{E8BB}', cr, 10.0, theme.text);
                    }
                    let b = thumb_box(*cell);
                    // The saved picture sits under a live thumbnail too, so a
                    // window that draws nothing into DWM still shows something.
                    let pictured = crate::snapshot::draw(p, *hwnd, b);
                    if (*no_thumb || tags[i].is_some()) && !pictured {
                        // No live preview and no saved picture: a big icon instead.
                        p.fill_round_rect(b, 6.0, theme.text_dim.fade(0.12));
                        let sz = 40.0;
                        let ir = RectF::new(b.x + (b.w - sz) / 2.0, b.y + (b.h - sz) / 2.0, sz, sz);
                        match &icon {
                            Some(bm) => p.bitmap(bm, ir, 1.0),
                            None => p.glyph('\u{E737}', ir, 28.0, theme.text_dim),
                        }
                    }
                    if let Some(tag) = tags[i] {
                        if pictured || *no_thumb {
                            crate::snapshot::draw_tag(p, tag, b);
                        }
                    }
                }
            });
        }
    });
}

/// Arrow keys: 0 left, 1 right, 2 up, 3 down (in screen order, not MRU order).
fn move_sel(dir: isize) {
    with(|sw| {
        let Some(cur) = sw.items.get(sw.sel).map(|i| i.rect) else {
            return;
        };
        let (cx, cy) = (cur.x + cur.w / 2.0, cur.y + cur.h / 2.0);
        let n = sw.items.len();
        let pick = match dir {
            0 => Some((sw.sel + n - 1) % n),
            1 => Some((sw.sel + 1) % n),
            _ => {
                let down = dir == 3;
                sw.items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| {
                        let y = it.rect.y + it.rect.h / 2.0;
                        if down {
                            y > cy + 1.0
                        } else {
                            y < cy - 1.0
                        }
                    })
                    .min_by(|(_, a), (_, b)| {
                        let da = (
                            (a.rect.y - cur.y).abs(),
                            (a.rect.x + a.rect.w / 2.0 - cx).abs(),
                        );
                        let db = (
                            (b.rect.y - cur.y).abs(),
                            (b.rect.x + b.rect.w / 2.0 - cx).abs(),
                        );
                        da.0.total_cmp(&db.0).then(da.1.total_cmp(&db.1))
                    })
                    .map(|(i, _)| i)
            }
        };
        if let Some(i) = pick {
            sw.sel = i;
        }
    });
    repaint();
}

fn hide() {
    crate::app::schedule_trim();
    with(|sw| {
        sw.active = false;
        sw.shown = false;
        sw.hover = None;
        for it in sw.items.drain(..) {
            if it.thumb != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(it.thumb);
                }
            }
        }
        sw.mru.clear();
        let _ = unsafe { KillTimer(Some(sw.popup.hwnd), TIMER_SHOW) };
        crate::panel::hide(sw.popup.hwnd, sw.popup.motion());
    });
}

fn commit() {
    if !is_active() {
        return;
    }
    let target = selected();
    hide();
    crate::winkey::end_alt_tab();
    if let Some(h) = target {
        crate::winlist::activate(h);
    }
}

fn cancel() {
    hide();
    crate::winkey::end_alt_tab();
}

fn close_selected() {
    let Some(h) = selected() else { return };
    crate::winlist::close(h);
    // Rebuild without it; the window may take a moment to go away.
    let all = with(|s| s.all_desktops).unwrap_or(false);
    let next = with(|sw| {
        let pos = sw.mru.iter().position(|&i| i == sw.sel)?;
        let n = sw.mru.len();
        (n > 1).then(|| sw.items[sw.mru[(pos + 1) % n]].hwnd)
    })
    .flatten();
    build(all, next);
    with(|sw| {
        if let Some(i) = sw.items.iter().position(|i| i.hwnd == h) {
            if sw.items[i].thumb != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(sw.items[i].thumb);
                }
            }
            sw.items.remove(i);
            sw.mru.retain(|&m| m != i);
            for m in sw.mru.iter_mut() {
                if *m > i {
                    *m -= 1;
                }
            }
            if sw.sel > i {
                sw.sel -= 1;
            }
            sw.sel = sw.sel.min(sw.items.len().saturating_sub(1));
        }
    });
    if with(|s| s.items.is_empty()).unwrap_or(true) {
        cancel();
    } else if with(|s| s.shown).unwrap_or(false) {
        show();
    }
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    with(|sw| sw.popup.dip(lparam))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        crate::anim::WM_FRAME => {
            with(|sw| sw.pictures.frame(hwnd, sw.items.iter().map(|i| i.thumb)));
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SHOW => {
            let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            if is_active() {
                show();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let changed = dip(lparam).and_then(|(x, y)| {
                with(|sw| {
                    if sw.hover.is_none() && crate::util::pointer() == sw.came_at {
                        return false;
                    }
                    if !sw.tracking {
                        sw.tracking = crate::util::track_leave(hwnd);
                    }
                    let h = sw.items.iter().position(|i| i.rect.contains(x, y));
                    let c = h.is_some_and(|i| close_rect(sw.items[i].rect).contains(x, y));
                    let changed = sw.hover != h || sw.hover_close != c;
                    sw.hover = h;
                    sw.hover_close = c;
                    changed
                })
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let was = with(|sw| {
                (sw.tracking, sw.hover_close) = (false, false);
                sw.hover.take().is_some()
            });
            if was == Some(true) {
                repaint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let steps = crate::util::wheel_steps(wparam, 1.0);
            for _ in 0..steps.unsigned_abs() {
                step(steps > 0);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let Some((x, y)) = dip(lparam) else {
                return LRESULT(0);
            };
            let chip = with(|sw| {
                sw.chips.and_then(|(a, b)| {
                    if a.contains(x, y) {
                        Some(false)
                    } else if b.contains(x, y) {
                        Some(true)
                    } else {
                        None
                    }
                })
            })
            .flatten();
            if let Some(all) = chip {
                if with(|s| s.all_desktops != all).unwrap_or(false) {
                    handle(Op::ToggleDesktops, 0);
                }
                return LRESULT(0);
            }
            let hit = with(|sw| {
                sw.items
                    .iter()
                    .position(|i| i.rect.contains(x, y))
                    .map(|i| (i, close_rect(sw.items[i].rect).contains(x, y)))
            })
            .flatten();
            if let Some((i, on_close)) = hit {
                with(|sw| sw.sel = i);
                if on_close || msg == WM_MBUTTONUP {
                    close_selected();
                } else {
                    commit();
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden popup's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|sw| sw.popup.trim());
}
