//! Zone overlays:
//! - the drag overlay, shown while a window is being dragged (left held + right click),
//!   which highlights the zone under the pointer and snaps the window there on release;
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
use crate::{layout, util, winlist};

const CLASS: &str = "Beckon.Zones";
const TIMER_TRACK: usize = 1;
const TIMER_MESSAGE: usize = 2;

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
    target: HWND,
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
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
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

/// Right click during a drag: show the zones, or hide them if they are showing.
pub fn toggle_drag(target: HWND, theme: Theme, gap: u32) {
    if drag_active() {
        close();
        return;
    }
    close();
    let Some(m) = monitor_at(cursor()) else {
        return;
    };
    if open(Mode::Drag, m, theme, gap, target).is_some() {
        if let Some(h) = with(|o| o.hwnd) {
            unsafe {
                let _ = SetTimer(Some(h), TIMER_TRACK, 15, None);
            }
        }
        tick();
    }
}

/// The drag finished: snap the window into the highlighted zone(s).
pub fn drag_ended() {
    if !drag_active() {
        return;
    }
    let result = with(|o| (o.target, o.target_rect)).unwrap_or((HWND::default(), None));
    close();
    if let (h, Some(r)) = result {
        if !h.is_invalid() {
            layout::place_rect(h, r);
            winlist::activate(h);
            // Some windows finish their own move loop after the end event and
            // put themselves back where the drag left them; place them again.
            PENDING_PLACE.with(|p| p.set(Some((h.0 as isize, r))));
            unsafe {
                SetTimer(None, 0, 150, Some(replace_after_drag));
            }
        }
    }
}

thread_local! {
    static PENDING_PLACE: std::cell::Cell<Option<(isize, RECT)>> = const { std::cell::Cell::new(None) };
}

unsafe extern "system" fn replace_after_drag(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    if let Some((h, r)) = PENDING_PLACE.with(|p| p.take()) {
        let h = util::isize_to_hwnd(h);
        if IsWindow(Some(h)).as_bool() {
            layout::place_rect(h, r);
        }
    }
}

/// Opens the zone editor on the monitor at `at`.
pub fn open_editor(at: POINT, theme: Theme, gap: u32) {
    close();
    let Some(m) = monitor_at(at) else { return };
    if let Some(h) = open(Mode::Editor, m, theme, gap, HWND::default()) {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
            let _ = SetFocus(Some(h));
        }
        winlist::activate(h);
        with(|o| o.cursor = cursor());
        paint();
    }
}

fn open(mode: Mode, m: Monitor, theme: Theme, gap: u32, target: HWND) -> Option<HWND> {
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
        target,
        hover: None,
        anchor: None,
        selection: Vec::new(),
        target_rect: None,
        cursor: POINT::default(),
        shift: false,
        drag_div: None,
        message: String::new(),
        preset: None,
    };
    o.update_rects();
    OVERLAY.with(|s| *s.borrow_mut() = Some(o));
    if mode == Mode::Drag {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    Some(hwnd)
}

pub fn close() {
    let h = OVERLAY.with(|s| s.borrow_mut().take().map(|o| o.hwnd));
    if let Some(h) = h {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

fn create_window(mode: Mode, m: &Monitor) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: util::pcwstr(&class),
            ..Default::default()
        };
        RegisterClassExW(&wc);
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
            match Surface::new(self.hwnd, w_px, h_px) {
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
                        let c = self.local(&RECT {
                            left: self.cursor.x,
                            top: self.cursor.y,
                            right: self.cursor.x,
                            bottom: self.cursor.y,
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
                        p.fill_round_rect(*r, 8.0, if hot { panel.with_alpha(0.98) } else { panel });
                        p.stroke_round_rect(*r, 8.0, if hot { accent } else { theme.bar_border }, if hot { 2.0 } else { 1.0 });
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
                    let cw = 760.0f32.min(full.w - 40.0);
                    let card = RectF::new((full.w - cw) / 2.0, 24.0, cw, if message.is_empty() { 76.0 } else { 100.0 });
                    p.fill_round_rect(card, 10.0, panel.with_alpha(0.98));
                    p.stroke_round_rect(card, 10.0, theme.bar_border, 1.0);
                    p.text(&title, RectF::new(card.x + 18.0, card.y + 8.0, card.w - 36.0, 26.0), 14.0, 600, false, theme.text);
                    p.text(
                        "Click to split · Shift+click to split across · Drag a line to resize · Right-click a line to merge · 1–7 presets · Backspace clears · Enter saves · Esc cancels",
                        RectF::new(card.x + 18.0, card.y + 36.0, card.w - 36.0, 30.0),
                        12.0,
                        400,
                        false,
                        theme.text_dim,
                    );
                    if !message.is_empty() {
                        p.text(&message, RectF::new(card.x + 18.0, card.y + 66.0, card.w - 36.0, 26.0), 12.5, 600, false, accent);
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

/// Drag mode: follow the pointer, switch monitors, and update the highlighted zones.
fn tick() {
    let p = cursor();
    // Moving to another monitor rebuilds the overlay there.
    let switch = with(|o| {
        let h = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
        (h != o.monitor.handle).then_some((o.target, o.theme, o.gap as u32))
    })
    .flatten();
    if let Some((target, theme, gap)) = switch {
        close();
        if let Some(m) = monitor_at(p) {
            if let Some(h) = open(Mode::Drag, m, theme, gap, target) {
                unsafe {
                    let _ = SetTimer(Some(h), TIMER_TRACK, 15, None);
                }
            }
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
        let (sel, rect) = match (o.anchor, hover) {
            (Some(a), Some(b)) => {
                let (s, r) = zones::span(&o.rects, a, b);
                (s, Some(r))
            }
            (None, Some(b)) => (vec![b], Some(o.rects[b])),
            _ => (Vec::new(), None),
        };
        o.hover = hover;
        let changed = sel != o.selection || o.surface.is_none();
        o.selection = sel;
        o.target_rect = rect;
        changed
    });
    if changed == Some(true) {
        paint();
    }
}

fn editor_key(vk: VIRTUAL_KEY) -> bool {
    match vk {
        VK_ESCAPE => {
            close();
        }
        VK_RETURN => {
            let saved = with(|o| {
                match o.preset {
                    Some(name) => zones::assign_preset(&o.monitor, name),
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
        k if (0x31..=0x37).contains(&k.0) => {
            let idx = (k.0 - 0x31) as usize;
            with(|o| {
                let (name, label) = zones::PRESETS[idx];
                if let Some(z) = zones::preset(name) {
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
    let mut p = POINT {
        x: (lparam.0 & 0xFFFF) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    };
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
        (WM_TIMER, _) if wparam.0 == TIMER_TRACK => {
            tick();
            LRESULT(0)
        }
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
        (WM_KEYUP, Some(Mode::Editor)) if wparam.0 as u16 == VK_SHIFT.0 => {
            with(|o| o.shift = false);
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
                o.shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
                if let Some(mut d) = o.drag_div {
                    let (fx, fy) = o.frac_at(p);
                    o.preset = None;
                    d.pos = zones::move_divider(&mut o.zones, d, if d.vertical { fx } else { fy });
                    o.drag_div = Some(d);
                    o.update_rects();
                }
            });
            paint();
            LRESULT(0)
        }
        (WM_LBUTTONDOWN, Some(Mode::Editor)) => {
            let p = screen_point(hwnd, lparam);
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let capture = with(|o| {
                o.cursor = p;
                if let Some(d) = o.divider_at(p) {
                    o.drag_div = Some(d);
                    return true;
                }
                if let Some(i) = o.zone_at_frac(p) {
                    let (fx, fy) = o.frac_at(p);
                    let ok = if shift {
                        zones::split(&mut o.zones, i, fy, false)
                    } else {
                        zones::split(&mut o.zones, i, fx, true)
                    };
                    if ok {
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
            if with(|o| o.drag_div.take().is_some()) == Some(true) {
                let _ = ReleaseCapture();
            }
            paint();
            LRESULT(0)
        }
        (WM_RBUTTONUP, Some(Mode::Editor)) => {
            let p = screen_point(hwnd, lparam);
            with(|o| match o.divider_at(p) {
                Some(d) => {
                    if zones::merge_at(&mut o.zones, d) {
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
