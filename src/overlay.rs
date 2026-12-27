//! Zone overlays:
//! - the drag overlay, shown while a window is being dragged, where a
//!   highlight glides to the zone under the pointer (`drag` runs it);
//! - the zone editor, a full-screen editor for one monitor's layout.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::anim::{self, Curve, Run};
use crate::layout::Frac;
use crate::monitors::Monitor;
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::zones::{self, Divider};
use crate::{util, winlist};

const CLASS: &str = "Beckon.Zones";
const TIMER_MESSAGE: usize = 1;
/// An overlay that was closed has faded out.
const TIMER_GONE: usize = 2;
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
    glow: Glow,
    /// Since when the pointer is close to a line between zones.
    near_line: Option<Instant>,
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
    /// How much each zone shows that the pointer is on it, 0 to 1.
    warm: Vec<Run>,
    /// The window that had the focus before the editor.
    back: HWND,
}

/// The highlight on the zones a dragged window goes to, in DIPs: it glides
/// from one place to the next.
struct Glow {
    from: RectF,
    to: RectF,
    way: Run,
    seen: Run,
}

/// A value that is where it stays.
fn still(v: f32) -> Run {
    Run::new(v, v, 0, Curve::Out)
}

fn run(from: f32, to: f32, ms: u32) -> Run {
    Run::new(from, to, if anim::enabled() { ms } else { 0 }, Curve::Out)
}

fn between(a: f32, b: f32, k: f32) -> f32 {
    a + (b - a) * k
}

impl Glow {
    fn new() -> Glow {
        Glow {
            from: RectF::default(),
            to: RectF::default(),
            way: still(1.0),
            seen: still(0.0),
        }
    }

    /// Sends it to `to`, or away. `first`: the overlay isn't up yet, and
    /// fades in with the highlight in place.
    fn aim(&mut self, to: Option<RectF>, first: bool) {
        let shown = self.seen.now();
        let Some(to) = to else {
            if self.seen.end() != 0.0 {
                self.seen = run(shown, 0.0, anim::ZONE_GLIDE_MS);
            }
            return;
        };
        if first || shown == 0.0 {
            (self.from, self.to, self.way) = (to, to, still(1.0));
        } else if to != self.to {
            self.from = self.now();
            self.to = to;
            self.way = run(0.0, 1.0, anim::ZONE_GLIDE_MS);
        }
        if first {
            self.seen = still(1.0);
        } else if self.seen.end() != 1.0 {
            self.seen = run(shown, 1.0, anim::ZONE_GLIDE_MS);
        }
    }

    fn now(&self) -> RectF {
        let (a, b, k) = (self.from, self.to, self.way.now());
        RectF::new(
            between(a.x, b.x, k),
            between(a.y, b.y, k),
            between(a.w, b.w, k),
            between(a.h, b.h, k),
        )
    }

    fn done(&self) -> bool {
        self.way.done() && self.seen.done()
    }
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
    /// Closed, and fading out.
    static LEAVING: RefCell<Vec<Overlay>> = const { RefCell::new(Vec::new()) };
    static DRAFT: RefCell<Option<Draft>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Overlay) -> R) -> Option<R> {
    OVERLAY.with(|o| o.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Runs `f` on the overlay in this window, also if it is fading out.
fn of<R>(hwnd: HWND, f: impl FnOnce(&mut Overlay) -> R) -> Option<R> {
    if with(|o| o.hwnd == hwnd) == Some(true) {
        return with(f);
    }
    LEAVING.with(|l| {
        let mut l = l.try_borrow_mut().ok()?;
        l.iter_mut().find(|o| o.hwnd == hwnd).map(f)
    })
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
    let back = unsafe { GetForegroundWindow() };
    if let Some(h) = open(Mode::Editor, m, theme, gap) {
        with(|o| {
            o.cursor = cursor();
            o.back = back;
            o.take_draft();
        });
        paint(h);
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
    crate::panel::show(hwnd, cmd, motion, 0.0, anim::ZONES_IN_MS);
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
        glow: Glow::new(),
        near_line: None,
        cursor: POINT::default(),
        shift: false,
        drag_div: None,
        message: String::new(),
        preset: None,
        free: false,
        undo: Vec::new(),
        base: Vec::new(),
        warm: Vec::new(),
        back: HWND::default(),
    };
    o.base = o.zones.clone();
    o.update_rects();
    OVERLAY.with(|s| *s.borrow_mut() = Some(o));
    Some(hwnd)
}

/// Takes the overlay away. True if it is up for a moment longer, fading out.
pub fn close() -> bool {
    let Some(mut o) = OVERLAY.with(|s| s.borrow_mut().take()) else {
        return false;
    };
    if !o.undo.is_empty() {
        DRAFT.with(|d| {
            *d.borrow_mut() = Some(Draft {
                monitor: o.monitor.rect,
                base: std::mem::take(&mut o.base),
                now: (o.zones.clone(), o.preset),
                undo: std::mem::take(&mut o.undo),
            })
        });
    }
    if o.mode == Mode::Editor && unsafe { GetForegroundWindow() } == o.hwnd {
        // Keys must not go to an editor that is fading out. Without a window
        // to give the focus to, Windows finds one when the editor is gone.
        if !can_take_focus(o.back) {
            destroy(o);
            return false;
        }
        winlist::activate(o.back);
    }
    leave(o)
}

fn can_take_focus(hwnd: HWND) -> bool {
    unsafe {
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && winlist::is_task_window(hwnd)
    }
}

/// Fades the overlay out, or takes it away at once (false). Its window goes
/// once that is done.
fn leave(o: Overlay) -> bool {
    let motion = o.surface.as_ref().map(Surface::motion);
    match motion {
        Some(m) if anim::enabled() && unsafe { IsWindowVisible(o.hwnd) }.as_bool() => {
            let ms = anim::ZONES_OUT_MS;
            m.fade_out(ms);
            if unsafe { SetTimer(Some(o.hwnd), TIMER_GONE, ms + 20, None) } == 0 {
                destroy(o);
                return false;
            }
            let_clicks_through(o.hwnd);
            LEAVING.with(|l| l.borrow_mut().push(o));
            true
        }
        _ => {
            destroy(o);
            false
        }
    }
}

/// Clicks go to what is behind the window, also in other programs. Windows
/// does that only for layered windows. An overlay becomes one when it leaves
/// and not earlier: should that ever keep it from being shown, only its fade
/// is lost.
fn let_clicks_through(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let more = (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | more);
        let _ = SetLayeredWindowAttributes(hwnd, Default::default(), 255, LWA_ALPHA);
    }
}

fn destroy(o: Overlay) {
    unsafe {
        let _ = DestroyWindow(o.hwnd);
    }
}

/// It has faded out.
fn gone(hwnd: HWND) {
    let o = LEAVING.with(|l| {
        let mut l = l.borrow_mut();
        let i = l.iter().position(|o| o.hwnd == hwnd)?;
        Some(l.remove(i))
    });
    if let Some(o) = o {
        destroy(o);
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

    /// Editor: the zone under the pointer, unless a line is being dragged.
    fn pointed(&self) -> Option<usize> {
        match self.drag_div {
            Some(_) => None,
            None => self.zone_at_frac(self.cursor),
        }
    }

    /// Editor: lets the zone under the pointer light up, and the last one
    /// go out.
    fn warm_up(&mut self) {
        let on = self.pointed();
        let goal = |i: usize| if on == Some(i) { 1.0 } else { 0.0 };
        if self.warm.len() != self.zones.len() {
            // Other zones: nothing to fade from.
            self.warm = (0..self.zones.len()).map(|i| still(goal(i))).collect();
        }
        for (i, w) in self.warm.iter_mut().enumerate() {
            if w.end() != goal(i) {
                *w = run(w.now(), goal(i), anim::ZONE_GLIDE_MS);
            }
        }
    }

    /// Whether something on it is still moving or fading.
    fn busy(&self) -> bool {
        match self.mode {
            Mode::Drag => !self.glow.done(),
            Mode::Editor => self.warm.iter().any(|w| !w.done()),
        }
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
        if self.mode == Mode::Editor {
            self.warm_up();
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
                // Outlines of zones side by side don't touch.
                let inset = (4.0 - self.gap as f32 / 2.0 / self.scale()).max(0.0);
                let glow = self.glow.now().inset(inset, inset);
                let seen = self.glow.seen.now();
                surface.draw(dpi, |p| {
                    // Mid grey shows on dark and on light windows.
                    for (i, r) in rects.iter().enumerate() {
                        let r = r.inset(inset, inset);
                        p.stroke_round_rect(r, 8.0, Rgba::hex(0x808080, 0.32), 1.0);
                        let number = Rgba::hex(0x999999, 0.62);
                        p.text(&(i + 1).to_string(), r, 20.0, 600, true, number);
                    }
                    if seen > 0.0 {
                        p.fill_round_rect(glow, 8.0, accent.with_alpha(0.20 * seen));
                        p.stroke_round_rect(glow, 8.0, accent.with_alpha(0.70 * seen), 2.0);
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
                    Rgba::hex(0x141414, 0.94)
                } else {
                    Rgba::hex(0xF3F3F3, 0.94)
                };
                let hover_zone = self.pointed();
                let warm: Vec<f32> = self.warm.iter().map(Run::now).collect();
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
                        let k = warm[i];
                        p.fill_round_rect(*r, 8.0, panel.with_alpha(between(panel.3, 0.98, k)));
                        p.stroke_round_rect(*r, 8.0, theme.bar_border.fade(1.0 - k), 1.0);
                        p.stroke_round_rect(*r, 8.0, accent.with_alpha(0.70 * k), 2.0);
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
                    // With room for a message, so that it stays the same size.
                    let card = RectF::new((full.w - cw) / 2.0, 24.0, cw, 110.0);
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

fn paint(hwnd: HWND) {
    let done = of(hwnd, |o| {
        // Asked first: what ends while it is drawn still needs its last frame.
        let busy = o.busy();
        (o.render(), busy || o.busy())
    });
    match done {
        Some((false, _)) => {
            crate::render::reset_gfx();
            of(hwnd, |o| o.surface = None);
        }
        Some((true, true)) => anim::next_frame(hwnd),
        _ => {}
    }
}

/// How close to a line between zones covers both of them, in DIPs.
const LINE_REACH: f32 = 24.0;
/// How long the pointer stays there before it covers both. Moving across a
/// line goes straight from one zone to the other.
const LINE_REST: Duration = Duration::from_millis(100);

/// Drag mode: follow the pointer, switch monitors, and update the highlighted zones.
pub fn follow(p: POINT) {
    // On another monitor its overlay fades in while this one fades out.
    let switch = with(|o| {
        let h = unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) };
        (o.mode == Mode::Drag && h != o.monitor.handle).then_some((o.theme, o.gap as u32))
    })
    .flatten();
    if let Some((theme, gap)) = switch {
        let old = OVERLAY.with(|s| s.borrow_mut().take());
        let new = monitor_at(p).and_then(|m| open(Mode::Drag, m, theme, gap));
        match old {
            Some(old) if new.is_some() => {
                leave(old);
            }
            old => OVERLAY.with(|s| *s.borrow_mut() = old),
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
                let mut near = zones::zones_at(&o.rects, p.x, p.y, reach);
                if near.len() < 2 {
                    o.near_line = None;
                } else if o.near_line.get_or_insert_with(Instant::now).elapsed() < LINE_REST {
                    near = hover.into_iter().collect();
                }
                zones::span_all(&o.rects, &near)
            }
            _ => None,
        };
        let (sel, rect) = picked.map_or((Vec::new(), None), |(s, r)| (s, Some(r)));
        o.hover = hover;
        let first = o.surface.is_none();
        let changed = sel != o.selection || first;
        o.selection = sel;
        o.target_rect = rect;
        if changed {
            let to = rect.map(|r| o.local(&r));
            o.glow.aim(to, first);
        }
        changed.then_some((o.hwnd, first))
    });
    if let Some((hwnd, first)) = changed.flatten() {
        paint(hwnd);
        if first {
            fade_in(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

fn editor_key(hwnd: HWND, vk: VIRTUAL_KEY) -> bool {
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
            paint(hwnd);
        }
        VK_SHIFT => {
            with(|o| o.shift = true);
            paint(hwnd);
        }
        VK_MENU => {
            with(|o| o.free = true);
            paint(hwnd);
        }
        VK_Z if crate::winkey::key_held(VK_CONTROL) => {
            with(|o| o.undo());
            paint(hwnd);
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
            paint(hwnd);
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
    // One that is fading out lets the mouse through, like the drag overlay.
    let mode = match with(|o| (o.hwnd == hwnd).then_some(o.mode)).flatten() {
        None => of(hwnd, |_| Mode::Drag),
        mode => mode,
    };
    match (msg, mode) {
        (anim::WM_FRAME, _) => {
            paint(hwnd);
            LRESULT(0)
        }
        (WM_TIMER, _) if wparam.0 == TIMER_GONE => {
            let _ = KillTimer(Some(hwnd), TIMER_GONE);
            gone(hwnd);
            LRESULT(0)
        }
        (WM_NCHITTEST, Some(Mode::Drag)) => LRESULT(HTTRANSPARENT as isize),
        (WM_MOUSEACTIVATE, Some(Mode::Drag)) => LRESULT(MA_NOACTIVATE as isize),
        (WM_TIMER, _) if wparam.0 == TIMER_MESSAGE => {
            let _ = KillTimer(Some(hwnd), TIMER_MESSAGE);
            of(hwnd, |o| o.message.clear());
            paint(hwnd);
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
            if editor_key(hwnd, VIRTUAL_KEY(wparam.0 as u16)) {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        // A "system" key while Alt is still down, as after Alt+Shift+Z.
        (WM_KEYUP | WM_SYSKEYUP, Some(Mode::Editor)) if wparam.0 as u16 == VK_SHIFT.0 => {
            with(|o| o.shift = false);
            paint(hwnd);
            LRESULT(0)
        }
        // Not passed on: Windows would open the window's (missing) menu.
        (WM_KEYUP | WM_SYSKEYUP, Some(Mode::Editor)) if wparam.0 as u16 == VK_MENU.0 => {
            with(|o| o.free = false);
            paint(hwnd);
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
            paint(hwnd);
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
            paint(hwnd);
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
            paint(hwnd);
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
            paint(hwnd);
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

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: RectF = RectF {
        x: 0.0,
        y: 0.0,
        w: 100.0,
        h: 50.0,
    };
    const RIGHT: RectF = RectF { x: 100.0, ..LEFT };

    #[test]
    fn the_highlight_glides_from_where_it_is() {
        let mut g = Glow::new();
        assert_eq!(g.seen.now(), 0.0);
        // The overlay fades in with it in place.
        g.aim(Some(LEFT), true);
        assert_eq!((g.now(), g.seen.now()), (LEFT, 1.0));
        assert!(g.done());
        g.aim(Some(RIGHT), false);
        assert!(g.now().x < 50.0 && !g.done());
        // Halfway, and back.
        g.way = still(0.5);
        g.aim(Some(LEFT), false);
        assert_eq!((g.from.x, g.to), (50.0, LEFT));
        // Away from all zones it fades where it is.
        g.way = still(1.0);
        g.aim(None, false);
        assert_eq!((g.now(), g.seen.end()), (LEFT, 0.0));
        // Once it is gone it comes back in place, without a glide.
        g.seen = still(0.0);
        g.aim(Some(RIGHT), false);
        assert_eq!((g.now(), g.seen.end()), (RIGHT, 1.0));
    }
}
