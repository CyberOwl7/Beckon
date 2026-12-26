//! Zone overlays:
//! - the drag overlay, shown while a window is being dragged ,
//!   which highlights the zone under the pointer (`drag` runs it);
//! - the zone editor, a full-screen editor for one monitor's layout.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::layout::Frac;
use crate::monitors::Monitor;
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::zones::{self, Divider};
use crate::{util, winlist};

const CLASS: &str = "Beckon.Zones";
const TIMER_MESSAGE: usize = 1;
/// How close a line in the editor comes to a good place before it takes it,
/// in DIPs.
const SNAP: f32 = 12.0;

/// The help card: what the mouse does, then the keys.
const HELP: [&str; 2] = [
    "Click to split · Shift+click to split across · Drag a line to resize · Right-click a line to merge · Alt: don't snap",
    "1–7 presets · Ctrl+Z undoes · Backspace clears · Enter saves · Esc cancels",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Drag,
    Editor,
}

struct Overlay {
    hwnd: HWND,
    surface: Option<Surface>,
    mode: Mode,
    monitor: Monitor,
    theme: Theme,
    gap: i32,
    zones: Vec<Frac>,
    /// Zone rectangles in screen pixels.
    rects: Vec<RECT>,
    // Drag mode.
    hover: Option<usize>,
    anchor: Option<usize>,
    selection: Vec<usize>,
    target_rect: Option<RECT>,
    // Editor mode.
    cursor: POINT,
    shift: bool,
    drag_div: Option<Divider>,
    message: String,
    /// Preset loaded with a number key and not edited since: saved by name.
    preset: Option<&'static str>,
    /// Alt is held: lines go where they are put, without snapping.
    free: bool,
    /// The zones before each change, for Ctrl+Z.
    undo: Vec<Edited>,
    /// The monitor's layout when the editor opened.
    base: Vec<Frac>,
}

/// Zones in the editor, and the preset they are, if any.
type Edited = (Vec<Frac>, Option<&'static str>);

/// Changes left unsaved by clicking away from the editor.
struct Draft {
    monitor: RECT,
    base: Vec<Frac>,
    now: Edited,
    undo: Vec<Edited>,
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
    static DRAFT: RefCell<Option<Draft>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Overlay) -> R) -> Option<R> {
    OVERLAY.with(|o| o.try_borrow_mut().ok()?.as_mut().map(f))
}

fn monitor_at(p: POINT) -> Option<Monitor> {
    let h = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
    let all = crate::monitors::all();
    all.iter()
        .find(|m| m.handle == h)
        .cloned()
        .or_else(|| all.into_iter().next())
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

pub fn drag_active() -> bool {
    with(|o| o.mode == Mode::Drag).unwrap_or(false)
}

/// Shows the zones of the monitor at `p` while a window is dragged.
pub fn show_drag(p: POINT, theme: Theme, gap: u32) {
    close();
    let Some(m) = monitor_at(p) else {
        return;
    };
    if open(Mode::Drag, m, theme, gap).is_some() {
        follow(p);
    }
}

/// Where a dragged window goes when it is let go now, if the zones are up and
/// one is pointed at.
pub fn drag_target() -> Option<RECT> {
    with(|o| o.target_rect.filter(|_| o.mode == Mode::Drag)).flatten()
}

/// Opens the zone editor on the monitor at `at`.
pub fn open_editor(at: POINT, theme: Theme, gap: u32) {
    close();
    let Some(m) = monitor_at(at) else { return };
    if let Some(h) = open(Mode::Editor, m, theme, gap) {
        with(|o| {
            o.cursor = cursor();
            o.take_draft();
        });
        paint();
        fade_in(h, SW_SHOW);
        unsafe {
            let _ = SetForegroundWindow(h);
            let _ = SetFocus(Some(h));
        }
        winlist::activate(h);
    }
}

/// Shows the overlay, once it has been drawn.
fn fade_in(hwnd: HWND, cmd: SHOW_WINDOW_CMD) {
    let motion = with(|o| o.surface.as_ref().map(Surface::motion)).flatten();
    crate::panel::show(hwnd, cmd, motion, 0.0, crate::anim::TIP_MS);
}

fn open(mode: Mode, m: Monitor, theme: Theme, gap: u32) -> Option<HWND> {
    let hwnd = match create_window(mode, &m) {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("zone overlay failed: {e}");
            return None;
        }
    };
    let zones = zones::layout_for(&m);
    let mut o = Overlay {
        hwnd,
        surface: None,
        mode,
        monitor: m,
        theme,
        gap: gap.min(64) as i32,
        zones,
        rects: Vec::new(),
        hover: None,
        anchor: None,
        selection: Vec::new(),
        target_rect: None,
        cursor: POINT::default(),
        shift: false,
        drag_div: None,
        message: String::new(),
        preset: None,
        free: false,
        undo: Vec::new(),
        base: Vec::new(),
    };
    o.base = o.zones.clone();
    o.update_rects();
    OVERLAY.with(|s| *s.borrow_mut() = Some(o));
    Some(hwnd)
}

pub fn close() {
    let o = OVERLAY.with(|s| s.borrow_mut().take());
    if let Some(o) = o {
        let h = o.hwnd;
        if !o.undo.is_empty() {
            DRAFT.with(|d| {
                *d.borrow_mut() = Some(Draft {
                    monitor: o.monitor.rect,
                    base: o.base,
                    now: (o.zones, o.preset),
                    undo: o.undo,
                })
            });
        }
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

fn create_window(mode: Mode, m: &Monitor) -> windows::core::Result<HWND> {
    unsafe {
        util::register_class(CLASS, Some(wndproc), Default::default())?;
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let mut ex = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP;
        if mode == Mode::Drag {
            ex |= WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
        }
        let r = m.rect;
        CreateWindowExW(
            ex,
            util::pcwstr(&class),
            w!("Beckon Zones"),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

impl Overlay {
    fn scale(&self) -> f32 {
        self.monitor.scale()
    }

    fn update_rects(&mut self) {
        let work = self.monitor.work;
        self.rects = self
            .zones
            .iter()
            .map(|f| zones::zone_rect(work, *f, self.gap))
            .collect();
    }

    /// Screen pixels to DIPs relative to the overlay.
    fn local(&self, r: &RECT) -> RectF {
        let s = self.scale();
        RectF::new(
            (r.left - self.monitor.rect.left) as f32 / s,
            (r.top - self.monitor.rect.top) as f32 / s,
            (r.right - r.left) as f32 / s,
            (r.bottom - r.top) as f32 / s,
        )
    }

    /// Cursor position as fractions of the work area.
    fn frac_at(&self, p: POINT) -> (f32, f32) {
        let w = self.monitor.work;
        (
            (p.x - w.left) as f32 / (w.right - w.left).max(1) as f32,
            (p.y - w.top) as f32 / (w.bottom - w.top).max(1) as f32,
        )
    }

    fn divider_at(&self, p: POINT) -> Option<Divider> {
        let w = self.monitor.work;
        let (fx, fy) = self.frac_at(p);
        let tol = 8.0 * self.scale() + self.gap as f32 / 2.0;
        zones::divider_at(
            &self.zones,
            fx,
            fy,
            tol / (w.right - w.left).max(1) as f32,
            tol / (w.bottom - w.top).max(1) as f32,
        )
    }

    /// Brings back changes left unsaved here, unless the layout was changed
    /// some other way since.
    fn take_draft(&mut self) {
        let ours = |d: &mut Draft| d.monitor == self.monitor.rect && d.base == self.base;
        if let Some(d) = DRAFT.with(|c| c.borrow_mut().take_if(ours)) {
            (self.zones, self.preset) = d.now;
            self.undo = d.undo;
            self.update_rects();
            self.flash("Your unsaved changes are back · Enter saves them, Esc drops them");
        }
    }

    /// Call before changing the zones.
    fn remember(&mut self) {
        self.undo.push((self.zones.clone(), self.preset));
    }

    fn undo(&mut self) {
        match self.undo.pop() {
            Some((zones, preset)) => {
                (self.zones, self.preset) = (zones, preset);
                self.drag_div = None;
                self.update_rects();
            }
            None => self.flash("Nothing to undo"),
        }
    }

    /// Where a line drawn (or dragged) to `p` goes, as a fraction.
    fn line_at(&self, p: POINT, vertical: bool, splits: Option<usize>) -> f32 {
        let (fx, fy) = self.frac_at(p);
        let at = if vertical { fx } else { fy };
        if self.free {
            return at;
        }
        let w = self.monitor.work;
        let len = if vertical {
            w.right - w.left
        } else {
            w.bottom - w.top
        };
        let tol = SNAP * self.scale() / len.max(1) as f32;
        zones::snap_line(&self.zones, at, vertical, tol, self.drag_div, splits)
    }

    fn zone_at_frac(&self, p: POINT) -> Option<usize> {
        let (fx, fy) = self.frac_at(p);
        self.zones
            .iter()
            .position(|z| fx >= z.0 && fx < z.0 + z.2 && fy >= z.1 && fy < z.1 + z.3)
    }

    fn render(&mut self) -> bool {
        let w_px = (self.monitor.rect.right - self.monitor.rect.left) as u32;
        let h_px = (self.monitor.rect.bottom - self.monitor.rect.top) as u32;
        if self.surface.is_none() {
            match Surface::panel(self.hwnd, w_px, h_px) {
                Ok(s) => self.surface = Some(s),
                Err(e) => {
                    tracing::error!("zone surface failed: {e}");
                    return true;
                }
            }
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(w_px, h_px);
        }
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let theme = self.theme;
        let accent = theme.accent;
        let rects: Vec<RectF> = self.rects.iter().map(|r| self.local(r)).collect();
        let dpi = self.monitor.dpi as f32;
        match self.mode {
            Mode::Drag => {
                let sel = &self.selection;
                let span = self.target_rect.map(|r| self.local(&r));
                surface.draw(dpi, |p| {
                    for (i, r) in rects.iter().enumerate() {
                        let on = sel.contains(&i);
                        p.fill_round_rect(*r, 8.0, accent.with_alpha(if on { 0.40 } else { 0.10 }));
                        p.stroke_round_rect(
                            *r,
                            8.0,
                            accent.with_alpha(if on { 0.95 } else { 0.5 }),
                            2.0,
                        );
                        p.text(
                            &(i + 1).to_string(),
                            *r,
                            40.0,
                            600,
                            true,
                            Rgba::hex(0xFFFFFF, if on { 0.9 } else { 0.5 }),
                        );
                    }
                    if let Some(s) = span.filter(|_| sel.len() > 1) {
                        p.stroke_round_rect(s, 8.0, Rgba::hex(0xFFFFFF, 0.9), 3.0);
                    }
                })
            }
            Mode::Editor => {
                let full = RectF::new(
                    0.0,
                    0.0,
                    w_px as f32 / self.scale(),
                    h_px as f32 / self.scale(),
                );
                let panel = if theme.dark {
                    Rgba::hex(0x2B2B2B, 0.92)
                } else {
                    Rgba::hex(0xF3F3F3, 0.94)
                };
                let hover_zone = if self.drag_div.is_some() {
                    None
                } else {
                    self.zone_at_frac(self.cursor)
                };
                let div = self.drag_div.or_else(|| self.divider_at(self.cursor));
                let split_preview = match (div, hover_zone) {
                    (None, Some(i)) => {
                        let r = rects[i];
                        let at = self.line_at(self.cursor, !self.shift, Some(i));
                        let wk = self.monitor.work;
                        let x = wk.left + (at * (wk.right - wk.left) as f32).round() as i32;
                        let y = wk.top + (at * (wk.bottom - wk.top) as f32).round() as i32;
                        let c = self.local(&RECT {
                            left: x,
                            top: y,
                            right: x,
                            bottom: y,
                        });
                        Some(if self.shift {
                            RectF::new(r.x, c.y - 1.0, r.w, 2.0)
                        } else {
                            RectF::new(c.x - 1.0, r.y, 2.0, r.h)
                        })
                    }
                    _ => None,
                };
                let div_rect = div.map(|d| {
                    let wk = self.monitor.work;
                    let (ww, wh) = ((wk.right - wk.left) as f32, (wk.bottom - wk.top) as f32);
                    let to_screen =
                        |fx: f32, fy: f32| (wk.left as f32 + fx * ww, wk.top as f32 + fy * wh);
                    let (a, b) = if d.vertical {
                        (to_screen(d.pos, d.from), to_screen(d.pos, d.to))
                    } else {
                        (to_screen(d.from, d.pos), to_screen(d.to, d.pos))
                    };
                    let r = self.local(&RECT {
                        left: a.0 as i32,
                        top: a.1 as i32,
                        right: b.0 as i32,
                        bottom: b.1 as i32,
                    });
                    if d.vertical {
                        RectF::new(r.x - 2.0, r.y, 4.0, r.h)
                    } else {
                        RectF::new(r.x, r.y - 2.0, r.w, 4.0)
                    }
                });
                let sizes: Vec<String> = self
                    .rects
                    .iter()
                    .map(|r| format!("{} × {}", r.right - r.left, r.bottom - r.top))
                    .collect();
                let title = format!(
                    "Zones for display {} · {}",
                    self.monitor.number,
                    zones::layout_name(&self.monitor)
                );
                let message = self.message.clone();
                surface.draw(dpi, |p| {
                    p.fill_round_rect(full, 0.0, Rgba::hex(0x000000, 0.45));
                    for (i, r) in rects.iter().enumerate() {
                        let hot = hover_zone == Some(i);
                        p.fill_round_rect(
                            *r,
                            8.0,
                            if hot { panel.with_alpha(0.98) } else { panel },
                        );
                        p.stroke_round_rect(
                            *r,
                            8.0,
                            if hot { accent } else { theme.bar_border },
                            if hot { 2.0 } else { 1.0 },
                        );
                        let mid = RectF::new(r.x, r.y + r.h / 2.0 - 40.0, r.w, 56.0);
                        p.text(&(i + 1).to_string(), mid, 44.0, 600, true, theme.text);
                        let sub = RectF::new(r.x, r.y + r.h / 2.0 + 16.0, r.w, 24.0);
                        p.text(&sizes[i], sub, 13.0, 400, true, theme.text_dim);
                    }
                    if let Some(s) = split_preview {
                        p.fill_round_rect(s, 1.0, accent);
                    }
                    if let Some(d) = div_rect {
                        p.fill_round_rect(d, 2.0, accent);
                    }
                    // Help card at the top.
                    let cw = 860.0f32.min(full.w - 40.0);
                    let card = RectF::new(
                        (full.w - cw) / 2.0,
                        24.0,
                        cw,
                        if message.is_empty() { 86.0 } else { 110.0 },
                    );
                    p.fill_round_rect(card, 10.0, panel.with_alpha(0.98));
                    p.stroke_round_rect(card, 10.0, theme.bar_border, 1.0);
                    p.text(
                        &title,
                        RectF::new(card.x + 18.0, card.y + 8.0, card.w - 36.0, 26.0),
                        14.0,
                        600,
                        false,
                        theme.text,
                    );
                    for (i, line) in HELP.iter().enumerate() {
                        let at = RectF::new(
                            card.x + 18.0,
                            card.y + 36.0 + 20.0 * i as f32,
                            card.w - 36.0,
                            20.0,
                        );
                        p.text(line, at, 12.0, 400, false, theme.text_dim);
                    }
                    if !message.is_empty() {
                        p.text(
                            &message,
                            RectF::new(card.x + 18.0, card.y + 78.0, card.w - 36.0, 26.0),
                            12.5,
                            600,
                            false,
                            accent,
                        );
                    }
                })
            }
        }
    }

    fn flash(&mut self, text: &str) {
        self.message = text.to_string();
        unsafe {
            let _ = SetTimer(Some(self.hwnd), TIMER_MESSAGE, 2500, None);
        }
    }
}

fn paint() {
    let ok = with(|o| o.render());
    if ok == Some(false) {
        crate::render::reset_gfx();
        with(|o| o.surface = None);
    }
}

/// How close to a line between zones covers both of them, in DIPs.
const LINE_REACH: f32 = 24.0;

/// Drag mode: follow the pointer, switch monitors, and update the highlighted zones.
pub fn follow(p: POINT) {
    // On another monitor its overlay comes up first, in full, and then this
    // one goes: nothing blinks.
    let switch = with(|o| {
        let h = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
        (o.mode == Mode::Drag && h != o.monitor.handle).then_some((
            o.hwnd,
            o.theme,
            o.gap as u32,
            o.surface.is_some(),
        ))
    })
    .flatten();
    let mut old = None;
    if let Some((hwnd, theme, gap, shown)) = switch {
        if monitor_at(p)
            .and_then(|m| open(Mode::Drag, m, theme, gap))
            .is_some()
        {
            old = Some((hwnd, shown));
        }
    }
    let ctrl = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0;
    let changed = with(|o| {
        let hover = zones::zone_at(&o.rects, p.x, p.y);
        if ctrl {
            if o.anchor.is_none() {
                o.anchor = o.hover.or(hover);
            }
        } else {
            o.anchor = None;
        }
        let picked = match (o.anchor, hover) {
            (Some(a), Some(b)) => Some(zones::span(&o.rects, a, b)),
            (None, Some(_)) => {
                let reach = (LINE_REACH * o.scale()) as i32 + o.gap / 2;
                zones::span_all(&o.rects, &zones::zones_at(&o.rects, p.x, p.y, reach))
            }
            _ => None,
        };
        let (sel, rect) = picked.map_or((Vec::new(), None), |(s, r)| (s, Some(r)));
        o.hover = hover;
        let changed = sel != o.selection || o.surface.is_none();
        o.selection = sel;
        o.target_rect = rect;
        changed.then_some((o.hwnd, o.surface.is_none()))
    });
    if let Some((hwnd, first)) = changed.flatten() {
        paint();
        match old {
            Some((_, true)) if first => {
                if let Some(m) = with(|o| o.surface.as_ref().map(Surface::motion)).flatten() {
                    m.set(1.0, 0.0);
                }
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            _ if first => fade_in(hwnd, SW_SHOWNOACTIVATE),
            _ => {}
        }
    }
    if let Some((h, _)) = old {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

fn editor_key(vk: VIRTUAL_KEY) -> bool {
    match vk {
        VK_ESCAPE => {
            with(|o| o.undo.clear());
            close();
        }
        VK_RETURN => {
            let saved = with(|o| {
                o.undo.clear();
                match o.preset {
                    Some(name) => zones::assign(&o.monitor, name),
                    None => zones::save_custom(&o.monitor, &o.zones),
                }
                o.monitor.number
            });
            close();
            if let Some(n) = saved {
                tracing::info!(monitor = n, "zone layout saved");
            }
        }
        VK_BACK => {
            with(|o| {
                o.remember();
                o.zones = vec![Frac(0.0, 0.0, 1.0, 1.0)];
                o.preset = None;
                o.update_rects();
                o.flash("Cleared: click to split");
            });
            paint();
        }
        VK_SHIFT => {
            with(|o| o.shift = true);
            paint();
        }
        VK_MENU => {
            with(|o| o.free = true);
            paint();
        }
        VK_Z if crate::winkey::key_held(VK_CONTROL) => {
            with(|o| o.undo());
            paint();
        }
        k if (0x31..=0x37).contains(&k.0) => {
            let idx = (k.0 - 0x31) as usize;
            with(|o| {
                let (name, label) = zones::PRESETS[idx];
                if let Some(z) = zones::preset(name) {
                    o.remember();
                    o.zones = z;
                    o.preset = Some(name);
                    o.update_rects();
                    o.flash(&format!("Preset: {label}"));
                }
            });
            paint();
        }
        _ => return false,
    }
    true
}

fn screen_point(hwnd: HWND, lparam: LPARAM) -> POINT {
    let mut p = crate::util::lparam_point(lparam);
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut p);
    }
    p
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let mode = with(|o| o.mode);
    match (msg, mode) {
        (WM_NCHITTEST, Some(Mode::Drag)) => LRESULT(HTTRANSPARENT as isize),
        (WM_MOUSEACTIVATE, Some(Mode::Drag)) => LRESULT(MA_NOACTIVATE as isize),
        (WM_TIMER, _) if wparam.0 == TIMER_MESSAGE => {
            let _ = KillTimer(Some(hwnd), TIMER_MESSAGE);
            with(|o| o.message.clear());
            paint();
            LRESULT(0)
        }
        (WM_ACTIVATE, Some(Mode::Editor)) => {
            // Switching away cancels the editor so it never blocks the screen.
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        (WM_CLOSE, _) => {
            if with(|o| o.hwnd == hwnd) == Some(true) {
                close();
            }
            LRESULT(0)
        }
        (WM_KEYDOWN | WM_SYSKEYDOWN, Some(Mode::Editor)) => {
            if editor_key(VIRTUAL_KEY(wparam.0 as u16)) {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // A "system" key while Alt is still down, as after Alt+Shift+Z.
        (WM_KEYUP | WM_SYSKEYUP, Some(Mode::Editor)) if wparam.0 as u16 == VK_SHIFT.0 => {
            with(|o| o.shift = false);
            paint();
            LRESULT(0)
        }
        // Not passed on: Windows would open the window's (missing) menu.
        (WM_KEYUP | WM_SYSKEYUP, Some(Mode::Editor)) if wparam.0 as u16 == VK_MENU.0 => {
            with(|o| o.free = false);
            paint();
            LRESULT(0)
        }
        (WM_SETCURSOR, Some(Mode::Editor)) => {
            let id = with(|o| match o.drag_div.or_else(|| o.divider_at(o.cursor)) {
                Some(d) if d.vertical => IDC_SIZEWE,
                Some(_) => IDC_SIZENS,
                None => IDC_CROSS,
            })
            .unwrap_or(IDC_ARROW);
            if let Ok(c) = LoadCursorW(None, id) {
                SetCursor(Some(c));
            }
            LRESULT(1)
        }
        (WM_MOUSEMOVE, Some(Mode::Editor)) => {
            let p = screen_point(hwnd, lparam);
            with(|o| {
                o.cursor = p;
                o.shift = crate::winkey::key_held(VK_SHIFT);
                o.free = crate::winkey::key_held(VK_MENU);
                if let Some(mut d) = o.drag_div {
                    let to = o.line_at(p, d.vertical, None);
                    o.preset = None;
                    d.pos = zones::move_divider(&mut o.zones, d, to);
                    o.drag_div = Some(d);
                    o.update_rects();
                }
            });
            paint();
            LRESULT(0)
        }
        (WM_LBUTTONDOWN, Some(Mode::Editor)) => {
            let p = screen_point(hwnd, lparam);
            let shift = crate::winkey::key_held(VK_SHIFT);
            let capture = with(|o| {
                o.cursor = p;
                if let Some(d) = o.divider_at(p) {
                    o.remember();
                    o.drag_div = Some(d);
                    return true;
                }
                if let Some(i) = o.zone_at_frac(p) {
                    let at = o.line_at(p, !shift, Some(i));
                    let before = (o.zones.clone(), o.preset);
                    if zones::split(&mut o.zones, i, at, !shift) {
                        o.undo.push(before);
                        o.preset = None;
                        o.update_rects();
                    } else {
                        o.flash("Too small to split there");
                    }
                }
                false
            });
            if capture == Some(true) {
                SetCapture(hwnd);
            }
            paint();
            LRESULT(0)
        }
        (WM_LBUTTONUP, Some(Mode::Editor)) => {
            with(|o| {
                // Only clicked: nothing to undo.
                if o.drag_div.take().is_some() && o.undo.last().is_some_and(|(z, _)| *z == o.zones)
                {
                    if let Some((_, preset)) = o.undo.pop() {
                        o.preset = preset;
                    }
                }
            });
            let _ = ReleaseCapture();
            paint();
            LRESULT(0)
        }
        (WM_RBUTTONUP, Some(Mode::Editor)) => {
            let p = screen_point(hwnd, lparam);
            with(|o| match o.divider_at(p) {
                Some(d) => {
                    let before = (o.zones.clone(), o.preset);
                    if zones::merge_at(&mut o.zones, d) {
                        o.undo.push(before);
                        o.preset = None;
                        o.update_rects();
                    } else {
                        o.flash("These zones don't line up, so they can't be merged here");
                    }
                }
                None => o.flash("Right-click a line between two zones to merge them"),
            });
            paint();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// The zones of the monitor `hwnd` is on, for the menu: (fractions, pixel rects).
pub fn zones_for_window(hwnd: HWND, gap: u32) -> Option<(Vec<Frac>, Vec<RECT>)> {
    let h =
        unsafe { windows::Win32::Graphics::Gdi::MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let m = crate::monitors::all().into_iter().find(|m| m.handle == h)?;
    let fr = zones::layout_for(&m);
    let rects = fr
        .iter()
        .map(|f| zones::zone_rect(m.work, *f, gap.min(64) as i32))
        .collect();
    Some((fr, rects))
}
