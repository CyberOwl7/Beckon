//! Beckon's own right-click menus, drawn like the rest of Beckon (rounded
//! acrylic panel, icons, theme colors, density and text size) instead of the
//! plain Windows menu.
//!
//! `show` works like `TrackPopupMenu` with `TPM_RETURNCMD`: it runs its own
//! message loop until an item is picked or the menu is dismissed, and returns
//! the picked item's id. Submenus open to the side on hover, Right or Enter,
//! and stay while the pointer is on its way there across other items.
//! Keys: Up/Down move, Right/Enter open or pick, Left/Esc go back or close,
//! a letter jumps to the next item starting with it.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.Popup";
const WM_MOUSELEAVE: u32 = 0x02A3;
const PAD: f32 = 4.0;
const SEP_H: f32 = 9.0;
const MIN_W: f32 = 200.0;
const MAX_W: f32 = 380.0;
const TEXT: f32 = 13.0;
/// Rows shown before a menu scrolls (long window lists).
const MAX_ROWS: usize = 18;
/// A pointer that stops on its way to a submenu for this long (ms) means the
/// item it is on.
const AIM_REST: u32 = 250;
const TIMER_AIM: usize = 1;
const WM_REPAINT: u32 = WM_APP + 1;

fn row_h() -> f32 {
    32.0 * crate::render::density()
}

fn header_h() -> f32 {
    40.0 * crate::render::density()
}

/// One menu entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: usize,
    pub text: String,
    /// A Segoe Fluent Icons glyph shown on the left.
    pub icon: Option<char>,
    /// A file, app or window whose own icon is shown instead of `icon`.
    pub image: Option<Image>,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Image {
    Target(String),
    Window(isize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Normal,
    Disabled,
    /// Shows a check mark (the current desktop, for example).
    Checked,
    /// Turns red on hover (Close window).
    Danger,
    /// Larger, bold first row with the app's icon (picking it is allowed).
    Header,
    Separator,
    Sub(Vec<Item>),
}

impl Item {
    pub fn new(id: usize, text: &str) -> Item {
        Item {
            id,
            text: text.to_string(),
            icon: None,
            image: None,
            kind: Kind::Normal,
        }
    }

    pub fn sep() -> Item {
        Item {
            kind: Kind::Separator,
            ..Item::new(0, "")
        }
    }

    pub fn sub(text: &str, items: Vec<Item>) -> Item {
        Item {
            kind: Kind::Sub(items),
            ..Item::new(0, text)
        }
    }

    pub fn header(id: usize, text: &str) -> Item {
        Item {
            kind: Kind::Header,
            ..Item::new(id, text)
        }
    }

    pub fn icon(mut self, c: char) -> Item {
        self.icon = Some(c);
        self
    }

    pub fn image(mut self, i: Image) -> Item {
        self.image = Some(i);
        self
    }

    pub fn danger(mut self) -> Item {
        self.kind = Kind::Danger;
        self
    }

    pub fn checked(mut self, on: bool) -> Item {
        if on {
            self.kind = Kind::Checked;
        }
        self
    }

    #[allow(dead_code)]
    pub fn disabled(mut self, off: bool) -> Item {
        if off {
            self.kind = Kind::Disabled;
        }
        self
    }

    fn selectable(&self) -> bool {
        !matches!(self.kind, Kind::Separator | Kind::Disabled)
    }

    fn height(&self) -> f32 {
        match self.kind {
            Kind::Separator => SEP_H,
            Kind::Header => header_h(),
            _ => row_h(),
        }
    }
}

/// Icons used across Beckon's menus (Segoe Fluent Icons).
pub mod icons {
    pub const MINIMIZE: char = '\u{E921}';
    pub const MAXIMIZE: char = '\u{E922}';
    pub const RESTORE: char = '\u{E923}';
    pub const MONITOR: char = '\u{E7F4}';
    pub const PIN: char = '\u{E718}';
    pub const UNPIN: char = '\u{E77A}';
    pub const DESKTOPS: char = '\u{E7C4}';
    pub const CLOSE: char = '\u{E8BB}';
    pub const CLOSE_ALL: char = '\u{E711}';
    pub const OPEN: char = '\u{E8A7}';
    pub const RENAME: char = '\u{E8AC}';
    pub const LEFT: char = '\u{E72B}';
    pub const RIGHT: char = '\u{E72A}';
    pub const FOLDER_OPEN: char = '\u{E838}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const SETTINGS: char = '\u{E713}';
    pub const EDIT: char = '\u{E70F}';
    pub const ADD: char = '\u{E710}';
    pub const NEW_GROUP: char = '\u{E8F4}';
    pub const MENU: char = '\u{E700}';
    pub const REPORT: char = '\u{EBE8}';
    pub const UPDATE: char = '\u{E896}';
    pub const WINDOW: char = '\u{E737}';
    pub const RECENT: char = '\u{E81C}';
}

struct Level {
    hwnd: HWND,
    surface: Option<Surface>,
    dpi: u32,
    size: (i32, i32),
    origin: POINT,
    items: Vec<Item>,
    /// Item tops in DIPs (unscrolled).
    tops: Vec<f32>,
    hover: Option<usize>,
    open_child: Option<usize>,
    /// The submenu stays for now, although `hover` is on another item: the
    /// pointer is on its way there.
    held: bool,
    scroll: f32,
    coast: crate::anim::Coast,
    tracking: bool,
    /// Last pointer position, so a move that isn't one doesn't steal the keyboard highlight.
    last_mouse: isize,
}

/// A menu is up. The mouse hook asks too, on its own thread.
static OPEN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static LEVELS: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
    static THEME: Cell<Option<Theme>> = const { Cell::new(None) };
    static DONE: Cell<bool> = const { Cell::new(false) };
    static RESULT: Cell<Option<usize>> = const { Cell::new(None) };
    /// The last menu closed because another window took focus.
    static LOST: Cell<bool> = const { Cell::new(false) };
    static AIM: RefCell<crate::aim::Aim> = RefCell::default();
}

/// True when the last menu closed because another window was activated
/// (a click in another app), rather than by a pick, Esc or a click on Beckon.
pub fn lost_focus() -> bool {
    LOST.with(|l| l.get())
}

/// True while a Beckon right-click menu is up.
pub fn is_open() -> bool {
    OPEN.load(Relaxed)
}

/// The menu's window (not a submenu's) while one is open.
pub fn window() -> Option<HWND> {
    LEVELS.with(|l| l.try_borrow().ok()?.first().map(|l| l.hwnd))
}

/// Closes an open Beckon right-click menu as if another app took focus, so
/// whatever opened it closes as well.
pub fn cancel() {
    if is_open() {
        LOST.with(|l| l.set(true));
        finish(None);
    }
}

fn finish(result: Option<usize>) {
    RESULT.with(|r| r.set(result));
    DONE.with(|d| d.set(true));
    let root = LEVELS.with(|l| l.try_borrow().ok().and_then(|l| l.first().map(|v| v.hwnd)));
    if let Some(h) = root {
        unsafe {
            let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

fn ours(hwnd: HWND) -> bool {
    LEVELS.with(|l| {
        l.try_borrow()
            .map_or(true, |l| l.iter().any(|v| v.hwnd == hwnd))
    })
}

/// Shows `items` at the pointer and waits. Returns the picked item's id, or
/// None if the menu was dismissed.
pub fn show(items: Vec<Item>, theme: Theme) -> Option<usize> {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    show_at(items, theme, pt)
}

/// Shows `items` from a bar: at screen x `x`, opening away from the bar's
/// inner edge `edge_y` (upward when `above`), so the bar never covers it.
pub fn show_from_bar(
    items: Vec<Item>,
    theme: Theme,
    x: i32,
    edge_y: i32,
    above: bool,
) -> Option<usize> {
    run(items, theme, Place::Edge(POINT { x, y: edge_y }, above))
}

/// Like `show`, with the menu's corner at `at` (screen pixels).
pub fn show_at(items: Vec<Item>, theme: Theme, at: POINT) -> Option<usize> {
    run(items, theme, Place::Point(at))
}

fn run(items: Vec<Item>, theme: Theme, place: Place) -> Option<usize> {
    if is_open() || items.iter().all(|i| !i.selectable()) || register().is_err() {
        return None;
    }
    OPEN.store(true, Relaxed);
    THEME.with(|t| t.set(Some(theme)));
    DONE.with(|d| d.set(false));
    LOST.with(|l| l.set(false));
    AIM.with(|a| a.take());
    RESULT.with(|r| r.set(None));
    crate::trayui::hide_tip();
    crate::preview::hide();
    open_level(items, place);
    unsafe {
        let mut msg = MSG::default();
        while !DONE.with(|d| d.get()) {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 == 0 {
                // WM_QUIT: hand it back to the main loop.
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if r.0 == -1 {
                break;
            }
            // A click on one of Beckon's other windows closes the menu and is
            // used up, like a Windows menu. Not on a bar: a click on another
            // button there means that button. (A right-click acts when the
            // button is let go, and that still reaches the bar.)
            if matches!(
                msg.message,
                WM_LBUTTONDOWN
                    | WM_RBUTTONDOWN
                    | WM_MBUTTONDOWN
                    | WM_NCLBUTTONDOWN
                    | WM_NCRBUTTONDOWN
            ) && !ours(msg.hwnd)
            {
                finish(None);
                if msg.message == WM_LBUTTONDOWN && crate::bar::is_bar(msg.hwnd) {
                    let _ = PostMessageW(Some(msg.hwnd), msg.message, msg.wParam, msg.lParam);
                }
                continue;
            }
            // Keys go to the root menu, whichever window has focus.
            if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR) && !ours(msg.hwnd) {
                if let Some(root) = LEVELS.with(|l| l.borrow().first().map(|v| v.hwnd)) {
                    msg.hwnd = root;
                }
            }
            let bill = crate::stats::message_got(&msg);
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            crate::stats::message_done(bill);
        }
    }
    close_from(0);
    OPEN.store(false, Relaxed);
    RESULT.with(|r| r.take())
}

enum Place {
    Point(POINT),
    /// From a bar's inner edge: above it (bottom bar) or below it (top bar).
    Edge(POINT, bool),
    /// Beside a row of the parent menu: the row's screen rect.
    Beside(RECT),
}

fn register() -> windows::core::Result<()> {
    util::register_class(CLASS, Some(wndproc), Default::default())
}

fn measure(s: &str, weight: u32) -> f32 {
    crate::render::gfx()
        .and_then(|g| g.text_format(TEXT, weight, false).map(|f| g.measure(s, &f)))
        .unwrap_or(s.chars().count() as f32 * 7.0)
}

fn layout(items: &[Item]) -> (f32, Vec<f32>, f32) {
    let mut tops = Vec::with_capacity(items.len());
    let mut y = PAD;
    let mut widest: f32 = 0.0;
    for it in items {
        tops.push(y);
        y += it.height();
        if it.kind != Kind::Separator {
            let wt = if it.kind == Kind::Header { 600 } else { 400 };
            widest = widest.max(measure(&it.text, wt));
        }
    }
    // Icon column, text, and room for a check mark or submenu arrow.
    let width = (widest + 44.0 + 44.0).clamp(MIN_W, MAX_W);
    (width, tops, y + PAD)
}

fn open_level(items: Vec<Item>, place: Place) {
    let _probe = crate::stats::probe("open pop-up menu");
    let point = match place {
        Place::Point(p) | Place::Edge(p, _) => p,
        Place::Beside(r) => POINT {
            x: r.right,
            y: r.top,
        },
    };
    let (work, dpi) = unsafe {
        let m = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(m, &mut mi);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcMonitor, dx.max(96))
    };
    let s = dpi as f32 / 96.0;
    let (wd, tops, full_h) = layout(&items);
    let checked = items.iter().position(|i| i.kind == Kind::Checked);
    // Long menus scroll: show at most MAX_ROWS rows' worth,
    // and never more than the screen has room for.
    let hd = full_h
        .min(PAD * 2.0 + MAX_ROWS as f32 * row_h())
        .min((work.bottom - work.top - 8) as f32 / s);
    let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
    let (x, y) = match place {
        Place::Point(p) => {
            // Open down-right of the pointer; flip where the screen ends
            // (on a bottom bar it opens upward).
            let x = if p.x + w <= work.right { p.x } else { p.x - w };
            let y = if p.y + h <= work.bottom - 4 {
                p.y
            } else {
                p.y - h
            };
            (x, y)
        }
        Place::Edge(p, above) => {
            let gap = (6.0 * s) as i32;
            let x = if p.x + w <= work.right { p.x } else { p.x - w };
            (x, if above { p.y - gap - h } else { p.y + gap })
        }
        Place::Beside(r) => {
            let x = if r.right + 2 + w <= work.right {
                r.right + 2
            } else {
                r.left - 2 - w
            };
            (x, r.top - (PAD * s) as i32)
        }
    };
    let x = crate::util::keep_inside(x, w, work.left, work.right, 4);
    let y = crate::util::keep_inside(y, h, work.top, work.bottom, 4);
    let depth = LEVELS.with(|l| l.borrow().len());
    // The first menu takes focus (so clicking elsewhere closes it and keys
    // reach it); submenus don't.
    let ex = if depth == 0 {
        WINDOW_EX_STYLE(0)
    } else {
        WS_EX_NOACTIVATE
    };
    let hwnd = unsafe {
        CreateWindowExW(
            ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            &windows::core::HSTRING::from(CLASS),
            w!("Beckon"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        )
    };
    let Ok(hwnd) = hwnd else {
        if depth == 0 {
            finish(None);
        }
        return;
    };
    if depth == 0 {
        crate::panel::dress(hwnd);
    } else {
        crate::panel::round(hwnd);
    }
    LEVELS.with(|l| {
        l.borrow_mut().push(Level {
            hwnd,
            surface: None,
            dpi,
            size: (w, h),
            origin: POINT { x, y },
            items,
            tops,
            hover: None,
            open_child: None,
            held: false,
            scroll: 0.0,
            coast: Default::default(),
            tracking: false,
            last_mouse: -1,
        })
    });
    if let Some(i) = checked {
        scroll_into_view(depth, i);
    }
    paint(hwnd);
    let motion = LEVELS.with(|l| {
        let l = l.borrow();
        let level = l.iter().find(|x| x.hwnd == hwnd)?;
        level.surface.as_ref().map(Surface::motion)
    });
    // A submenu comes up beside its row: it only fades.
    let (cmd, rise) = if depth == 0 {
        (SW_SHOW, crate::panel::rise_dressed(hwnd, point.y, dpi))
    } else {
        (SW_SHOWNOACTIVATE, 0.0)
    };
    crate::panel::show(hwnd, cmd, motion, rise, crate::anim::PANEL_IN_MS);
    unsafe {
        if depth == 0 {
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }
}

fn close_from(depth: usize) {
    let gone: Vec<Level> = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        if depth < l.len() {
            l.drain(depth..).collect()
        } else {
            Vec::new()
        }
    });
    if depth > 0 {
        LEVELS.with(|l| {
            if let Some(p) = l.borrow_mut().get_mut(depth - 1) {
                p.open_child = None;
            }
        });
    }
    for l in gone {
        unsafe {
            crate::trail::panel(l.hwnd, false);
            let _ = DestroyWindow(l.hwnd);
        }
    }
}

fn panel(theme: &Theme, depth: usize) -> Rgba {
    // Submenus are inactive windows, where the acrylic backdrop doesn't show,
    // so they are drawn solid.
    match (theme.dark, depth) {
        (true, 0) => crate::panel::fill(Rgba::hex(0x202020, 0.82), true),
        (true, _) => Rgba::hex(0x2B2B2B, 1.0),
        (false, 0) => crate::panel::fill(Rgba::hex(0xF7F7F7, 0.85), false),
        (false, _) => Rgba::hex(0xF9F9F9, 1.0),
    }
}

const DANGER: u32 = 0xC42B1C;

fn paint(hwnd: HWND) {
    let Some(theme) = THEME.with(|t| t.get()) else {
        return;
    };
    LEVELS.with(|l| {
        let Ok(mut l) = l.try_borrow_mut() else {
            return;
        };
        let Some(depth) = l.iter().position(|x| x.hwnd == hwnd) else {
            return;
        };
        let lv = &mut l[depth];
        let (w, h) = lv.size;
        // None yet, or made on a graphics device that has since been replaced.
        if !lv.surface.as_ref().is_some_and(|s| s.is_current()) {
            lv.surface = Surface::panel(hwnd, w as u32, h as u32).ok();
        }
        let s = lv.dpi as f32 / 96.0;
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        let Some(surf) = lv.surface.as_ref() else {
            return;
        };
        surf.draw(lv.dpi as f32, |p| {
            let r = RectF::new(0.0, 0.0, wd, hd);
            p.fill_round_rect(r, 8.0, panel(&theme, depth));
            p.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
            p.push_clip(RectF::new(0.0, PAD, wd, hd - 2.0 * PAD));
            for (i, it) in lv.items.iter().enumerate() {
                let y = lv.tops[i] - lv.scroll;
                let ih = it.height();
                if y + ih < 0.0 || y > hd {
                    continue;
                }
                if it.kind == Kind::Separator {
                    p.fill_round_rect(
                        RectF::new(PAD + 8.0, y + SEP_H / 2.0, wd - 2.0 * PAD - 16.0, 1.0),
                        0.0,
                        theme.bar_border,
                    );
                    continue;
                }
                let rr = RectF::new(PAD, y, wd - 2.0 * PAD, ih);
                let hot = lv.hover == Some(i) || lv.open_child == Some(i);
                let danger_hot = hot && it.kind == Kind::Danger;
                if danger_hot {
                    p.fill_round_rect(rr, 5.0, Rgba::hex(DANGER, 1.0));
                } else if hot && it.selectable() {
                    p.fill_round_rect(rr, 5.0, theme.hover);
                }
                let color = if danger_hot {
                    Rgba::hex(0xFFFFFF, 1.0)
                } else if it.kind == Kind::Disabled {
                    theme.text_dim
                } else {
                    theme.text
                };
                let header = it.kind == Kind::Header;
                let isz = if header { 20.0 } else { 16.0 };
                let ir = RectF::new(rr.x + 10.0, rr.y + (rr.h - isz) / 2.0, isz, isz);
                let bmp = match &it.image {
                    Some(Image::Target(t)) => crate::icons::for_target(t, true, p.px(isz)),
                    Some(Image::Window(h)) => {
                        crate::icons::for_window(util::isize_to_hwnd(*h), p.px(isz))
                    }
                    None => None,
                };
                match (bmp, it.icon) {
                    (Some(b), _) => p.bitmap(&b, ir, 1.0),
                    (None, Some(c)) => p.glyph(c, ir, if header { 16.0 } else { 14.0 }, color),
                    (None, None) if it.kind == Kind::Checked => {
                        p.glyph('\u{E73E}', ir, 13.0, color)
                    }
                    _ => {}
                }
                p.text(
                    &it.text,
                    RectF::new(rr.x + 36.0, rr.y, rr.w - 36.0 - 30.0, rr.h),
                    TEXT,
                    if header { 600 } else { 400 },
                    false,
                    color,
                );
                let right = RectF::new(rr.x + rr.w - 26.0, rr.y, 18.0, rr.h);
                match &it.kind {
                    Kind::Sub(_) => p.glyph('\u{E76C}', right, 10.0, theme.text_dim),
                    Kind::Checked if it.icon.is_some() || it.image.is_some() => {
                        p.glyph('\u{E73E}', right, 12.0, theme.accent)
                    }
                    _ => {}
                }
            }
            p.pop_clip();
            // More items than fit: where in the list this is.
            if lv.full_height() > hd + 1.0 {
                p.scroll_thumb(
                    RectF::new(wd - PAD + 0.5, PAD + 2.0, 2.0, hd - 2.0 * PAD - 4.0),
                    lv.scroll,
                    hd - 2.0 * PAD,
                    lv.full_height() - 2.0 * PAD,
                    theme.text_dim.fade(0.5),
                );
            }
        });
    });
}

/// The item under window y (pixels) in the level at `depth`.
fn item_at(depth: usize, y_px: i32) -> Option<usize> {
    LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let lv = l.get(depth)?;
        let y = y_px as f32 / (lv.dpi as f32 / 96.0) + lv.scroll;
        lv.items
            .iter()
            .enumerate()
            .find(|(i, it)| y >= lv.tops[*i] && y < lv.tops[*i] + it.height())
            .map(|(i, _)| i)
    })
}

fn depth_of(hwnd: HWND) -> Option<usize> {
    LEVELS.with(|l| l.try_borrow().ok()?.iter().position(|v| v.hwnd == hwnd))
}

/// Screen rect of item `i` in the level at `depth`.
fn item_screen_rect(depth: usize, i: usize) -> Option<RECT> {
    LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let lv = l.get(depth)?;
        let s = lv.dpi as f32 / 96.0;
        let top = lv.tops.get(i)? - lv.scroll;
        let h = lv.items.get(i)?.height();
        Some(RECT {
            left: lv.origin.x,
            top: lv.origin.y + (top * s) as i32,
            right: lv.origin.x + lv.size.0,
            bottom: lv.origin.y + ((top + h) * s) as i32,
        })
    })
}

/// Opens item `i`'s submenu (closing any deeper one). Returns false if it has none.
fn open_sub(depth: usize, i: usize, select_first: bool) -> bool {
    let sub = LEVELS.with(|l| {
        let l = l.borrow();
        let lv = l.get(depth)?;
        if lv.open_child == Some(i) && l.len() > depth + 1 {
            return Some(None); // already open
        }
        match &lv.items.get(i)?.kind {
            Kind::Sub(items) => Some(Some(items.clone())),
            _ => None,
        }
    });
    let Some(sub) = sub else {
        return false;
    };
    if let Some(items) = sub {
        close_from(depth + 1);
        let Some(r) = item_screen_rect(depth, i) else {
            return false;
        };
        LEVELS.with(|l| {
            if let Some(lv) = l.borrow_mut().get_mut(depth) {
                lv.open_child = Some(i);
            }
        });
        open_level(items, Place::Beside(r));
    }
    if select_first {
        LEVELS.with(|l| {
            if let Some(lv) = l.borrow_mut().get_mut(depth + 1) {
                lv.hover = lv.items.iter().position(|it| it.selectable());
            }
        });
    }
    repaint_all();
    true
}

/// Whether the pointer is on its way from the level at `depth` to its submenu.
fn aimed_at_child(depth: usize) -> bool {
    let child = LEVELS.with(|l| {
        let l = l.borrow();
        let parent = l.get(depth)?;
        let child = l.get(depth + 1)?;
        (parent.hover != parent.open_child).then_some(RECT {
            left: child.origin.x,
            top: child.origin.y,
            right: child.origin.x + child.size.0,
            bottom: child.origin.y + child.size.1,
        })
    });
    child.is_some_and(|r| AIM.with(|a| a.borrow().heads_for(&r, util::pointer(), util::now_ms())))
}

/// Leaves the submenu of the level at `depth` up until the pointer turns away
/// from it or rests.
fn hold_child(depth: usize) {
    LEVELS.with(|l| {
        if let Some(lv) = l.borrow_mut().get_mut(depth) {
            lv.held = true;
            unsafe { SetTimer(Some(lv.hwnd), TIMER_AIM, AIM_REST, None) };
        }
    });
}

/// Hovering a submenu's item opens it; hovering another one closes it.
fn follow_hover(depth: usize) {
    let hover = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        let lv = l.get_mut(depth)?;
        if std::mem::take(&mut lv.held) {
            let _ = unsafe { KillTimer(Some(lv.hwnd), TIMER_AIM) };
        }
        let i = lv.hover?;
        Some((i, matches!(lv.items[i].kind, Kind::Sub(_))))
    });
    match hover {
        Some((i, true)) => {
            open_sub(depth, i, false);
        }
        Some((_, false)) => close_from(depth + 1),
        None => {}
    }
}

/// Repaints every open list (also when icons read in the background arrive).
pub fn repaint_all() {
    let open: Vec<HWND> = LEVELS.with(|l| {
        l.try_borrow()
            .map(|l| l.iter().map(|x| x.hwnd).collect())
            .unwrap_or_default()
    });
    for hwnd in open {
        paint(hwnd);
    }
}

/// Picks item `i` of the level at `depth`: opens a submenu or finishes.
fn pick(depth: usize, i: usize) {
    let kind = LEVELS.with(|l| {
        l.borrow()
            .get(depth)
            .and_then(|lv| lv.items.get(i).map(|it| (it.kind.clone(), it.id)))
    });
    match kind {
        Some((Kind::Sub(_), _)) => {
            open_sub(depth, i, true);
        }
        Some((Kind::Separator | Kind::Disabled, _)) | None => {}
        Some((_, id)) => finish(Some(id)),
    }
}

impl Level {
    /// How high it would be with all its items showing.
    fn full_height(&self) -> f32 {
        self.tops.last().copied().unwrap_or(0.0)
            + self.items.last().map_or(0.0, |i| i.height())
            + PAD
    }

    /// The items moved under a pointer that didn't: highlight the one there.
    fn hover_again(&mut self) {
        let pt = util::pointer();
        let (x, y) = (pt.x - self.origin.x, pt.y - self.origin.y);
        if x < 0 || x >= self.size.0 || y < 0 || y >= self.size.1 {
            return;
        }
        let y = y as f32 * 96.0 / self.dpi as f32 + self.scroll;
        self.hover = self
            .items
            .iter()
            .zip(&self.tops)
            .position(|(it, top)| y >= *top && y < top + it.height())
            .filter(|&i| self.items[i].selectable());
    }

    fn scroll_by(&mut self, by: f32) {
        let max = (self.full_height() - self.size.1 as f32 * 96.0 / self.dpi as f32).max(0.0);
        let to = self.scroll + by;
        self.scroll = to.clamp(0.0, max);
        if self.scroll != to {
            self.coast.stop(); // at the end
        }
    }
}

/// Keeps item `i` of the level at `depth` scrolled into view.
fn scroll_into_view(depth: usize, i: usize) {
    LEVELS.with(|l| {
        if let Some(lv) = l.borrow_mut().get_mut(depth) {
            let s = lv.dpi as f32 / 96.0;
            let view = lv.size.1 as f32 / s - 2.0 * PAD;
            let top = lv.tops[i] - PAD;
            let bottom = top + lv.items[i].height();
            if top < lv.scroll {
                lv.coast.stop();
                lv.scroll = top;
            } else if bottom > lv.scroll + view {
                lv.coast.stop();
                lv.scroll = bottom - view;
            }
        }
    });
}

fn on_key(vk: VIRTUAL_KEY) {
    // Keys act on the deepest open menu.
    let depth = LEVELS.with(|l| l.borrow().len()).saturating_sub(1);
    let step = |dir: i32| {
        let next = LEVELS.with(|l| {
            let mut l = l.borrow_mut();
            let lv = l.get_mut(depth)?;
            let n = lv.items.len() as i32;
            let mut i = lv.hover.map_or(if dir > 0 { -1 } else { n }, |h| h as i32);
            for _ in 0..n {
                i = (i + dir).rem_euclid(n);
                if lv.items[i as usize].selectable() {
                    lv.hover = Some(i as usize);
                    return Some(i as usize);
                }
            }
            None
        });
        if let Some(i) = next {
            scroll_into_view(depth, i);
            close_from(depth + 1);
        }
        repaint_all();
    };
    match vk {
        VK_DOWN => step(1),
        VK_UP => step(-1),
        VK_RIGHT | VK_RETURN | VK_SPACE => {
            let hover = LEVELS.with(|l| l.borrow().get(depth).and_then(|v| v.hover));
            match hover {
                Some(i) => {
                    let is_sub = LEVELS.with(|l| {
                        l.borrow()
                            .get(depth)
                            .is_some_and(|v| matches!(v.items[i].kind, Kind::Sub(_)))
                    });
                    if is_sub || vk != VK_RIGHT {
                        pick(depth, i);
                    }
                }
                None if vk == VK_RIGHT => {}
                None => step(1),
            }
        }
        VK_LEFT | VK_ESCAPE => {
            if depth == 0 {
                if vk == VK_ESCAPE {
                    finish(None);
                }
            } else {
                close_from(depth);
                repaint_all();
            }
        }
        VK_HOME | VK_END => {
            LEVELS.with(|l| {
                if let Some(lv) = l.borrow_mut().get_mut(depth) {
                    lv.hover = if vk == VK_HOME {
                        lv.items.iter().position(|it| it.selectable())
                    } else {
                        lv.items.iter().rposition(|it| it.selectable())
                    };
                }
            });
            let h = LEVELS.with(|l| l.borrow().get(depth).and_then(|v| v.hover));
            if let Some(i) = h {
                scroll_into_view(depth, i);
            }
            repaint_all();
        }
        _ => {}
    }
}

/// A letter jumps to the next item whose text starts with it.
fn on_char(c: char) {
    let c = c.to_lowercase().next().unwrap_or(c);
    let depth = LEVELS.with(|l| l.borrow().len()).saturating_sub(1);
    let hit = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        let lv = l.get_mut(depth)?;
        let n = lv.items.len();
        let start = lv.hover.map_or(0, |h| h + 1);
        let i = (0..n).map(|k| (start + k) % n).find(|&k| {
            let it = &lv.items[k];
            it.selectable() && it.kind != Kind::Header && it.text.to_lowercase().starts_with(c)
        })?;
        lv.hover = Some(i);
        Some(i)
    });
    if let Some(i) = hit {
        scroll_into_view(depth, i);
        close_from(depth + 1);
        repaint_all();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            if depth_of(hwnd).is_some_and(|d| d > 0) {
                return LRESULT(MA_NOACTIVATE as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            // Another window took focus: close, unless it is one of our submenus.
            let other = HWND(lparam.0 as *mut _);
            if depth_of(hwnd) == Some(0) && !ours(other) && !DONE.with(|d| d.get()) {
                LOST.with(|l| l.set(true));
                finish(None);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            finish(None);
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            if vk == VK_MENU || vk == VK_F10 {
                finish(None);
            } else {
                on_key(vk);
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wparam.0 as u32).filter(|c| c.is_alphanumeric()) {
                on_char(c);
            }
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = LEVELS.with(|l| {
                let mut l = l.try_borrow_mut().ok()?;
                let lv = l.iter_mut().find(|v| v.hwnd == hwnd)?;
                let by = lv.coast.step(hwnd)?;
                lv.scroll_by(by);
                lv.hover_again();
                Some(())
            });
            if moved.is_some() {
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = crate::util::wheel_delta(wparam);
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let target = WindowFromPoint(pt);
            let Some(depth) = depth_of(target) else {
                return LRESULT(0);
            };
            LEVELS.with(|l| {
                if let Some(lv) = l.borrow_mut().get_mut(depth) {
                    let by = -delta as f32 / 120.0 * row_h() * 3.0;
                    let by = lv.coast.turn(lv.hwnd, delta, by);
                    lv.scroll_by(by);
                    lv.hover_again();
                }
            });
            close_from(depth + 1);
            repaint_all();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let Some(depth) = depth_of(hwnd) else {
                return LRESULT(0);
            };
            let i = item_at(depth, crate::util::lparam_point(lparam).y);
            AIM.with(|a| a.borrow_mut().moved(util::pointer(), util::now_ms()));
            // In a submenu: the items it crossed to get here don't count.
            LEVELS.with(|l| {
                for parent in l.borrow_mut().iter_mut().take(depth) {
                    if std::mem::take(&mut parent.held) {
                        parent.hover = parent.open_child;
                        let _ = KillTimer(Some(parent.hwnd), TIMER_AIM);
                        let _ = PostMessageW(Some(parent.hwnd), WM_REPAINT, WPARAM(0), LPARAM(0));
                    }
                }
            });
            let changed = LEVELS.with(|l| {
                let mut l = l.borrow_mut();
                let lv = l.get_mut(depth)?;
                if !lv.tracking {
                    lv.tracking = util::track_leave(hwnd);
                }
                if std::mem::replace(&mut lv.last_mouse, lparam.0) == lparam.0 {
                    return Some(false);
                }
                let i = i.filter(|&i| lv.items[i].selectable());
                let changed = lv.hover != i;
                lv.hover = i;
                Some(changed || lv.held)
            });
            if changed == Some(true) {
                if aimed_at_child(depth) {
                    hold_child(depth);
                } else {
                    follow_hover(depth);
                }
                repaint_all();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_AIM => {
            if let Some(depth) = depth_of(hwnd) {
                follow_hover(depth);
                repaint_all();
            }
            LRESULT(0)
        }
        WM_REPAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            LEVELS.with(|l| {
                if let Some(lv) = l.borrow_mut().iter_mut().find(|v| v.hwnd == hwnd) {
                    lv.tracking = false;
                    // The highlight goes back to an open submenu's item.
                    lv.hover = lv.open_child;
                }
            });
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            if let Some(depth) = depth_of(hwnd) {
                if let Some(i) = item_at(depth, crate::util::lparam_point(lparam).y) {
                    pick(depth, i);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
