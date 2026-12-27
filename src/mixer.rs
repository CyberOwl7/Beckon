//! The volume mixer: every output device and every app playing on it, each
//! with a volume slider, mute button and live level meter.
//!
//! Opens from the bar's volume icon, quick settings, the cursor menu or its
//! hotkey. Mouse: drag or scroll a slider, click the speaker to mute, click a
//! device's name to make it the default, right-click an app for "Play on".
//! Keys: Up/Down pick a row, Left/Right change it (Ctrl: by 10), M or Space
//! mutes, Enter makes a device the default, Esc closes.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::audio::{self, Device};
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.Mixer";
const WM_MOUSELEAVE: u32 = 0x02A3;
const WIDTH: f32 = 440.0;
const PAD: f32 = 8.0;
const TITLE_H: f32 = 40.0;
const DEVICE_H: f32 = 52.0;
const APP_H: f32 = 44.0;
const INDENT: f32 = 18.0;
const SLIDER_W: f32 = 150.0;
/// Level meters and outside changes: repaint this often (ms).
const TIMER_METER: usize = 1;
/// Apps starting and stopping sound, devices coming and going (ms).
const TIMER_RELOAD: usize = 2;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Row {
    Device(usize),
    App(usize, usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    /// The name: on a device, makes it the default.
    Name,
    Mute,
    Slider,
}

struct Mixer {
    hwnd: HWND,
    surface: Option<Surface>,
    dpi: u32,
    size: (i32, i32),
    origin: POINT,
    /// Where it opened from, to keep its edge there when it grows or shrinks.
    anchor: POINT,
    above: bool,
    theme: Theme,
    all_devices: bool,
    devices: Vec<Device>,
    hover: Option<(Row, Part)>,
    selected: Option<Row>,
    dragging: Option<Row>,
    tracking: bool,
    /// How far the rows are scrolled, when not all fit.
    scroll: f32,
    coast: crate::anim::Coast,
    /// The levels the last meter tick saw (see `levels`).
    levels: Vec<(u16, u16, bool, bool)>,
}

thread_local! {
    static MIXER: RefCell<Option<Mixer>> = const { RefCell::new(None) };
}

pub fn is_open() -> bool {
    MIXER.with(|m| m.try_borrow().map_or(true, |m| m.is_some()))
}

/// The mixer's window while it is open.
pub fn window() -> Option<HWND> {
    MIXER.with(|m| m.try_borrow().ok()?.as_ref().map(|m| m.hwnd))
}

fn with<R>(f: impl FnOnce(&mut Mixer) -> R) -> Option<R> {
    MIXER.with(|m| m.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Icons read in the background have arrived, or the batteries changed.
pub fn repaint() {
    paint();
}

/// Opens the mixer from `anchor` (a point on a bar's inner edge, or the
/// pointer), above it when `above`. Closes it if it is open.
pub fn toggle(anchor: POINT, above: bool, theme: Theme, all_devices: bool) {
    crate::bt::refresh_soon();
    if is_open() {
        close();
        return;
    }
    let _probe = crate::stats::probe("open mixer");
    if register().is_err() {
        return;
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            &windows::core::HSTRING::from(CLASS),
            w!("Volume mixer"),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        )
    };
    let Ok(hwnd) = hwnd else { return };
    crate::panel::dress(hwnd);
    MIXER.with(|m| {
        *m.borrow_mut() = Some(Mixer {
            hwnd,
            surface: None,
            dpi: 96,
            size: (0, 0),
            origin: POINT::default(),
            anchor,
            above,
            theme,
            all_devices,
            devices: audio::devices(all_devices),
            hover: None,
            selected: None,
            dragging: None,
            tracking: false,
            scroll: 0.0,
            coast: Default::default(),
            levels: Vec::new(),
        })
    });
    place();
    paint();
    let (motion, dpi) = MIXER.with(|m| {
        m.borrow().as_ref().map_or((None, 96), |m| {
            (m.surface.as_ref().map(Surface::motion), m.dpi)
        })
    });
    let rise = crate::panel::rise_dressed(hwnd, anchor.y, dpi);
    crate::panel::show(hwnd, SW_SHOW, motion, rise, crate::anim::PANEL_IN_MS);
    unsafe {
        crate::winlist::activate(hwnd);
        let _ = SetFocus(Some(hwnd));
        SetTimer(Some(hwnd), TIMER_METER, 50, None);
        SetTimer(Some(hwnd), TIMER_RELOAD, 1500, None);
    }
}

pub fn close() {
    crate::app::schedule_trim();
    let m = MIXER.with(|m| m.borrow_mut().take());
    if let Some(m) = m {
        unsafe {
            crate::trail::panel(m.hwnd, false);
            let _ = DestroyWindow(m.hwnd);
        }
    }
}

fn register() -> windows::core::Result<()> {
    util::register_class(CLASS, Some(wndproc), Default::default())
}

impl Mixer {
    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// Every row, with where it is now (rows scrolled out of view included).
    fn rows(&self) -> Vec<(Row, f32, f32)> {
        let mut out = Vec::new();
        let mut y = TITLE_H + PAD - self.scroll;
        for (d, dev) in self.devices.iter().enumerate() {
            out.push((Row::Device(d), y, DEVICE_H));
            y += DEVICE_H;
            for a in 0..dev.apps.len() {
                out.push((Row::App(d, a), y, APP_H));
                y += APP_H;
            }
            y += 4.0;
        }
        out
    }

    fn height(&self) -> f32 {
        let rows = self.rows();
        let body = rows
            .last()
            .map_or(TITLE_H + PAD + APP_H, |(_, y, h)| y + h + self.scroll);
        body + PAD + 4.0
    }

    /// How far the rows can scroll: 0 when all of them fit.
    fn max_scroll(&self) -> f32 {
        let over = self.height() - self.size.1 as f32 / self.scale();
        // Less than a pixel over is rounding, not a hidden row.
        if over < 1.0 {
            0.0
        } else {
            over
        }
    }

    /// Scrolls by `by`, as far as there are rows. True if it moved.
    fn scroll_by(&mut self, by: f32) -> bool {
        let want = self.scroll + by;
        let to = want.clamp(0.0, self.max_scroll());
        if to != want {
            self.coast.stop(); // at the end
        }
        std::mem::replace(&mut self.scroll, to) != to
    }

    /// Scrolls the selected row into view.
    fn show_selected(&mut self) {
        let row = self
            .rows()
            .into_iter()
            .find(|(r, _, _)| Some(*r) == self.selected);
        let Some((_, y, h)) = row else { return };
        let (top, bottom) = (TITLE_H + PAD, self.size.1 as f32 / self.scale() - PAD);
        if y < top {
            self.scroll_by(y - top);
        } else if y + h > bottom {
            self.scroll_by(y + h - bottom);
        }
    }

    fn parts(&self, row: Row, y: f32, h: f32) -> (RectF, RectF, RectF) {
        let x0 = match row {
            Row::Device(_) => PAD,
            Row::App(..) => PAD + INDENT,
        };
        let right = WIDTH - PAD;
        let pct = 38.0;
        let slider = RectF::new(right - pct - SLIDER_W, y, SLIDER_W, h);
        let mute = RectF::new(slider.x - 36.0, y + (h - 32.0) / 2.0, 32.0, 32.0);
        let name = RectF::new(x0, y, mute.x - 4.0 - x0, h);
        (name, mute, slider)
    }

    fn hit(&self, x: f32, y: f32) -> Option<(Row, Part)> {
        if y < TITLE_H {
            return None;
        }
        for (row, ry, rh) in self.rows() {
            if y < ry || y >= ry + rh {
                continue;
            }
            let (name, mute, slider) = self.parts(row, ry, rh);
            let part = if mute.contains(x, y) {
                Part::Mute
            } else if x >= slider.x - 6.0 && x <= slider.x + slider.w + 6.0 {
                Part::Slider
            } else if name.contains(x, y) {
                Part::Name
            } else {
                return Some((row, Part::Name));
            };
            return Some((row, part));
        }
        None
    }

    fn slider_value(&self, x: f32) -> f32 {
        let (_, _, s) = self.parts(Row::Device(0), 0.0, DEVICE_H);
        ((x - s.x - 8.0) / (s.w - 16.0)).clamp(0.0, 1.0)
    }

    fn volume(&self, row: Row) -> f32 {
        match row {
            Row::Device(d) => self.devices.get(d).map_or(0.0, |x| x.volume()),
            Row::App(d, a) => self
                .devices
                .get(d)
                .and_then(|x| x.apps.get(a))
                .map_or(0.0, |x| x.volume()),
        }
    }

    fn set_volume(&self, row: Row, v: f32) {
        match row {
            Row::Device(d) => {
                if let Some(x) = self.devices.get(d) {
                    x.set_volume(v)
                }
            }
            Row::App(d, a) => {
                if let Some(x) = self.devices.get(d).and_then(|x| x.apps.get(a)) {
                    x.set_volume(v)
                }
            }
        }
    }

    fn toggle_mute(&self, row: Row) {
        match row {
            Row::Device(d) => {
                if let Some(x) = self.devices.get(d) {
                    x.set_muted(!x.muted())
                }
            }
            Row::App(d, a) => {
                if let Some(x) = self.devices.get(d).and_then(|x| x.apps.get(a)) {
                    x.set_muted(!x.muted())
                }
            }
        }
    }

    /// Every row's volume, live level, mute and whether it is inactive, in
    /// steps about a pixel wide.
    fn levels(&self) -> Vec<(u16, u16, bool, bool)> {
        let step = |v: f32| (v.clamp(0.0, 1.0) * 400.0).round() as u16;
        let row = |vol: f32, muted: bool, peak: f32, inactive: bool| {
            // A muted row shows no live level.
            let live = if muted { 0.0 } else { vol * peak };
            (step(vol), step(live), muted, inactive)
        };
        let mut out = Vec::new();
        for d in &self.devices {
            out.push(row(d.volume(), d.muted(), d.peak(), false));
            for a in &d.apps {
                let peak = a.listen();
                out.push(row(a.volume(), a.muted(), peak, a.inactive()));
            }
        }
        out
    }

    /// Re-reads devices and apps, keeping the selection where it can.
    fn reload(&mut self) -> bool {
        let keep = self.selected.map(|r| self.row_key(r));
        let before: Vec<(String, Vec<String>)> = self
            .devices
            .iter()
            .map(|d| (d.id.clone(), d.apps.iter().map(|a| a.key.clone()).collect()))
            .collect();
        self.devices = audio::devices(self.all_devices);
        let after: Vec<(String, Vec<String>)> = self
            .devices
            .iter()
            .map(|d| (d.id.clone(), d.apps.iter().map(|a| a.key.clone()).collect()))
            .collect();
        self.selected = keep.and_then(|k| self.find_key(&k));
        if self.dragging.is_some() && before != after {
            self.dragging = None;
        }
        before != after
    }

    fn row_key(&self, r: Row) -> (String, Option<String>) {
        match r {
            Row::Device(d) => (
                self.devices
                    .get(d)
                    .map(|x| x.id.clone())
                    .unwrap_or_default(),
                None,
            ),
            Row::App(d, a) => {
                let dev = self.devices.get(d);
                (
                    dev.map(|x| x.id.clone()).unwrap_or_default(),
                    dev.and_then(|x| x.apps.get(a)).map(|x| x.key.clone()),
                )
            }
        }
    }

    fn find_key(&self, k: &(String, Option<String>)) -> Option<Row> {
        let d = self.devices.iter().position(|x| x.id == k.0)?;
        match &k.1 {
            None => Some(Row::Device(d)),
            Some(app) => self.devices[d]
                .apps
                .iter()
                .position(|a| &a.key == app)
                .map(|a| Row::App(d, a)),
        }
    }
}

/// Sizes and places the window from its anchor (after opening and whenever
/// the rows change).
fn place() {
    let Some((hwnd, anchor, above, hd)) = with(|m| (m.hwnd, m.anchor, m.above, m.height())) else {
        return;
    };
    let (work, dpi) = unsafe {
        let mon = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcMonitor, dx.max(96))
    };
    let s = dpi as f32 / 96.0;
    let w = (WIDTH * s).round() as i32;
    let h = ((hd * s).round() as i32).min(work.bottom - work.top - 16);
    let gap = (10.0 * s) as i32;
    let x = crate::util::keep_inside(anchor.x - w / 2, w, work.left, work.right, 8);
    let y = if above {
        anchor.y - gap - h
    } else {
        anchor.y + gap
    };
    let y = crate::util::keep_inside(y, h, work.top, work.bottom, 8);
    with(|m| {
        m.dpi = dpi;
        m.origin = POINT { x, y };
        if m.size != (w, h) {
            m.size = (w, h);
            match m.surface.as_mut() {
                Some(surf) => {
                    let _ = surf.resize(w as u32, h as u32);
                }
                None => m.surface = Surface::panel(hwnd, w as u32, h as u32).ok(),
            }
        }
        m.scroll_by(0.0);
    });
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
    }
}

fn panel(theme: &Theme) -> Rgba {
    let c = if theme.dark {
        Rgba::hex(0x202020, 0.85)
    } else {
        Rgba::hex(0xF7F7F7, 0.88)
    };
    crate::panel::fill(c, theme.dark)
}

fn paint() {
    MIXER.with(|m| {
        let Ok(mut m) = m.try_borrow_mut() else {
            return;
        };
        let Some(m) = m.as_mut() else { return };
        if m.surface.as_ref().is_some_and(|s| !s.is_current()) {
            // Made on a graphics device that has since been replaced.
            m.surface = Surface::panel(m.hwnd, m.size.0 as u32, m.size.1 as u32).ok();
        }
        let Some(surf) = m.surface.as_ref() else {
            return;
        };
        let s = m.scale();
        let (wd, hd) = (m.size.0 as f32 / s, m.size.1 as f32 / s);
        let theme = m.theme;
        let track = if theme.dark {
            Rgba::hex(0xFFFFFF, 0.16)
        } else {
            Rgba::hex(0x000000, 0.16)
        };
        surf.draw(m.dpi as f32, |p| {
            let r = RectF::new(0.0, 0.0, wd, hd);
            p.fill_round_rect(r, 8.0, panel(&theme));
            p.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
            // Title, with a link to Windows' sound settings.
            let tr = RectF::new(PAD + 8.0, 0.0, wd - 2.0 * PAD, TITLE_H);
            p.text("Volume mixer", tr, 14.0, 600, false, theme.text);
            let settings_r = RectF::new(wd - PAD - 32.0, (TITLE_H - 32.0) / 2.0, 32.0, 32.0);
            p.glyph('\u{E713}', settings_r, 13.0, theme.text_dim);
            p.fill_round_rect(
                RectF::new(PAD, TITLE_H - 1.0, wd - 2.0 * PAD, 1.0),
                0.0,
                theme.bar_border,
            );
            if m.devices.is_empty() {
                p.text(
                    "No sound output found",
                    RectF::new(PAD + 8.0, TITLE_H + PAD, wd - 2.0 * PAD, APP_H),
                    13.0,
                    400,
                    false,
                    theme.text_dim,
                );
            }
            p.push_clip(RectF::new(0.0, TITLE_H, wd, hd - TITLE_H));
            for (row, y, h) in m.rows() {
                if y > hd {
                    break;
                }
                if y + h < TITLE_H {
                    continue;
                }
                let (name_r, mute_r, slider_r) = m.parts(row, y, h);
                let rr = RectF::new(PAD, y, wd - 2.0 * PAD, h);
                let selected = m.selected == Some(row);
                let hovered = m.hover.map(|(r, _)| r) == Some(row);
                // Device rows: a slightly raised band, dark in the dark theme,
                // with an accent stripe (full accent on the default device).
                let (band, band_hover) = if theme.dark {
                    (Rgba::hex(0x2C2C2C, 1.0), Rgba::hex(0x363636, 1.0))
                } else {
                    (Rgba::hex(0xEBEBEB, 1.0), Rgba::hex(0xE2E2E2, 1.0))
                };
                if let Row::Device(d) = row {
                    let bg = if selected || hovered {
                        band_hover
                    } else {
                        band
                    };
                    p.fill_round_rect(rr.inset(0.0, 2.0), 6.0, bg);
                    let stripe = if m.devices[d].default {
                        theme.accent
                    } else {
                        theme.text_dim.with_alpha(0.35)
                    };
                    p.fill_round_rect(
                        RectF::new(rr.x + 1.0, rr.y + 10.0, 3.0, rr.h - 20.0),
                        1.5,
                        stripe,
                    );
                } else if selected || hovered {
                    p.fill_round_rect(rr.inset(0.0, 2.0), 6.0, theme.hover);
                }
                if selected {
                    p.stroke_round_rect(rr.inset(0.5, 2.5), 6.0, theme.accent, 1.0);
                }
                let (title, sub, vol, muted, peak, icon) = match row {
                    Row::Device(d) => {
                        let dev = &m.devices[d];
                        let sub = if dev.default {
                            "Default device".to_string()
                        } else if hovered
                            && m.hover.map(|(_, p)| p) == Some(Part::Name)
                            && audio::can_set_default()
                        {
                            "Click to make default".to_string()
                        } else {
                            String::new()
                        };
                        let sub = match (crate::bt::battery_for(&dev.name), sub.is_empty()) {
                            (Some(b), true) => format!("Battery {b}%"),
                            (Some(b), false) => format!("{sub} · Battery {b}%"),
                            (None, _) => sub,
                        };
                        let lower = dev.name.to_lowercase();
                        let glyph = if lower.contains("head") || lower.contains("ear") {
                            '\u{E7F6}'
                        } else {
                            '\u{E7F5}'
                        };
                        (
                            dev.name.clone(),
                            sub,
                            dev.volume(),
                            dev.muted(),
                            dev.peak(),
                            Err(glyph),
                        )
                    }
                    Row::App(d, a) => {
                        let app = &m.devices[d].apps[a];
                        let icon = match &app.exe {
                            Some(e) => Ok(e.clone()),
                            None => Err('\u{E7F3}'),
                        };
                        (
                            app.name.clone(),
                            if !app.system && app.inactive() {
                                "Inactive".to_string()
                            } else {
                                String::new()
                            },
                            app.volume(),
                            app.muted(),
                            app.peak(),
                            icon,
                        )
                    }
                };
                // Icon.
                let isz = if matches!(row, Row::Device(_)) {
                    22.0
                } else {
                    20.0
                };
                let ir = RectF::new(name_r.x + 6.0, y + (h - isz) / 2.0, isz, isz);
                match icon {
                    Ok(exe) => match crate::icons::for_target(&exe, true, p.px(isz)) {
                        Some(b) => p.bitmap(&b, ir, if muted { 0.5 } else { 1.0 }),
                        None => p.glyph('\u{E7F3}', ir, 15.0, theme.text),
                    },
                    Err(g) => p.glyph(g, ir, 16.0, theme.text),
                }
                // A dot on apps that are playing right now.
                if let Row::App(d, a) = row {
                    if m.devices[d].apps[a].audible() {
                        p.fill_circle(ir.x + ir.w, ir.y + ir.h, 3.5, theme.accent);
                    }
                }
                // Name (and the device's note under it).
                let nx = ir.x + isz + 10.0;
                let nw = name_r.x + name_r.w - nx;
                let weight = if matches!(row, Row::Device(_)) {
                    600
                } else {
                    400
                };
                if sub.is_empty() {
                    p.text(
                        &title,
                        RectF::new(nx, y, nw, h),
                        13.0,
                        weight,
                        false,
                        theme.text,
                    );
                } else {
                    p.text(
                        &title,
                        RectF::new(nx, y + 6.0, nw, h / 2.0 - 2.0),
                        13.0,
                        weight,
                        false,
                        theme.text,
                    );
                    p.text(
                        &sub,
                        RectF::new(nx, y + h / 2.0, nw, h / 2.0 - 6.0),
                        11.0,
                        400,
                        false,
                        if sub.starts_with("Default") {
                            theme.accent
                        } else {
                            theme.text_dim
                        },
                    );
                }
                // Mute button.
                if m.hover == Some((row, Part::Mute)) {
                    p.fill_round_rect(mute_r, 6.0, theme.hover);
                }
                let level = (vol * 100.0).round() as u32;
                p.glyph(
                    audio::glyph(level, muted),
                    mute_r,
                    14.0,
                    if muted { theme.text_dim } else { theme.text },
                );
                // Slider: track, live level, volume, thumb.
                let ty = y + h / 2.0;
                let tx = slider_r.x + 8.0;
                let tw = slider_r.w - 16.0;
                p.fill_round_rect(RectF::new(tx, ty - 2.0, tw, 4.0), 2.0, track);
                // Muted: a dim grey that reads as "off" without lighting up.
                let off = if theme.dark {
                    Rgba::hex(0x5C5C5C, 1.0)
                } else {
                    Rgba::hex(0xA0A0A0, 1.0)
                };
                let fill = if muted { off } else { theme.accent };
                p.fill_round_rect(RectF::new(tx, ty - 2.0, tw * vol, 4.0), 2.0, fill);
                if !muted && peak > 0.001 {
                    p.fill_round_rect(
                        RectF::new(tx, ty + 4.0, tw * vol * peak.min(1.0), 2.0),
                        1.0,
                        fill.with_alpha(0.7),
                    );
                }
                let thumb_x = tx + tw * vol;
                let big = m.dragging == Some(row) || m.hover == Some((row, Part::Slider));
                p.fill_circle(
                    thumb_x,
                    ty,
                    if big { 8.0 } else { 7.0 },
                    if theme.dark {
                        Rgba::hex(0x454545, 1.0)
                    } else {
                        Rgba::hex(0xFFFFFF, 1.0)
                    },
                );
                p.fill_circle(thumb_x, ty, if big { 4.5 } else { 3.5 }, fill);
                // Percent.
                p.text(
                    &level.to_string(),
                    RectF::new(slider_r.x + slider_r.w, y, 38.0, h),
                    12.5,
                    400,
                    true,
                    theme.text_dim,
                );
            }
            p.pop_clip();
            let track = RectF::new(wd - 5.0, TITLE_H + 4.0, 3.0, hd - TITLE_H - 8.0);
            let total = m.height() - TITLE_H;
            p.scroll_thumb(
                track,
                m.scroll,
                hd - TITLE_H,
                // Less than a pixel over is rounding.
                total - 1.0,
                theme.text_dim.with_alpha(0.6),
            );
        });
    });
}

fn settings_hit(x: f32, y: f32) -> bool {
    let wd = WIDTH;
    RectF::new(wd - PAD - 32.0, (TITLE_H - 32.0) / 2.0, 32.0, 32.0).contains(x, y)
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    with(|m| crate::util::lparam_dip(lparam, m.scale()))
}

/// An app's key, name, volume and (device id, name) it plays on.
type RuleCtx = (String, String, u32, Option<(String, String)>);

/// Right-click on a row: device or app actions.
fn row_menu(row: Row) {
    use crate::popup::{icons, Item};
    const DEFAULT: usize = 1;
    const SOUND_SETTINGS: usize = 2;
    const FOLLOW: usize = 3;
    const MUTE: usize = 4;
    const RULE_MUTE: usize = 5;
    const RULE_VOL: usize = 6;
    const RULE_DEV: usize = 7;
    const RULE_CLEAR: usize = 8;
    const RULES_PAGE: usize = 9;
    const PLAY_ON: usize = 100;
    // For "Always do this": the app's key and name, volume, and where it plays.
    let mut rule_ctx: Option<RuleCtx> = None;
    let Some((theme, items, targets, pids)) = with(|m| {
        let mut items = Vec::new();
        let mut targets: Vec<String> = Vec::new();
        let mut pids = Vec::new();
        match row {
            Row::Device(d) => {
                let dev = m.devices.get(d)?;
                if !dev.default && audio::can_set_default() {
                    items.push(Item::new(DEFAULT, "Make default device").icon('\u{E7F5}'));
                }
                items.push(
                    Item::new(MUTE, if dev.muted() { "Unmute" } else { "Mute" }).icon('\u{E74F}'),
                );
            }
            Row::App(d, a) => {
                let app = m.devices.get(d)?.apps.get(a)?;
                items.push(
                    Item::new(MUTE, if app.muted() { "Unmute" } else { "Mute" }).icon('\u{E74F}'),
                );
                if audio::can_route_apps() && !app.system && !app.pids.is_empty() {
                    let all = audio::devices(true);
                    let routed = app.pids.first().and_then(|p| audio::routed_to(*p));
                    let mut sub =
                        vec![Item::new(FOLLOW, "Default device").checked(routed.is_none())];
                    for (i, dev) in all.iter().enumerate() {
                        let on = routed
                            .as_deref()
                            .is_some_and(|r| audio::same_device(r, &dev.id));
                        sub.push(Item::new(PLAY_ON + i, &dev.name).checked(on));
                        targets.push(dev.id.clone());
                    }
                    items.push(Item::sub("Play on", sub).icon('\u{E7F5}'));
                    pids.clone_from(&app.pids);
                }
                if !app.system {
                    let vol = (app.volume() * 100.0).round() as u32;
                    // Where it plays: a device it was sent to, else the row's device.
                    let routed = app.pids.first().and_then(|p| audio::routed_to(*p));
                    let all = audio::devices(true);
                    let here = match routed {
                        Some(r) => all
                            .iter()
                            .find(|d| audio::same_device(&r, &d.id))
                            .map(|d| (d.id.clone(), d.name.clone())),
                        None => m.devices.get(d).map(|x| (x.id.clone(), x.name.clone())),
                    };
                    let rule = crate::apprules::for_app(&app.key);
                    let r = rule.clone().unwrap_or_default();
                    let mut sub = vec![
                        Item::new(RULE_MUTE, "Start muted").checked(r.mute == Some(true)),
                        Item::new(RULE_VOL, &format!("Start at {vol}%"))
                            .checked(r.volume == Some(vol)),
                    ];
                    if audio::can_route_apps() {
                        if let Some((_, name)) = &here {
                            let on = r.device.is_some() && r.device_name.as_deref() == Some(name);
                            sub.push(
                                Item::new(RULE_DEV, &format!("Always play on {name}")).checked(on),
                            );
                        }
                    }
                    if rule.is_some() {
                        sub.push(Item::sep());
                        sub.push(Item::new(RULE_CLEAR, "Forget the rule").icon(icons::CLOSE));
                    }
                    sub.push(Item::new(RULES_PAGE, "All app rules…").icon(icons::SETTINGS));
                    items.push(Item::sub("Always do this", sub).icon('\u{E823}'));
                    rule_ctx = Some((app.key.clone(), app.name.clone(), vol, here));
                }
            }
        }
        items.push(Item::sep());
        items.push(Item::new(SOUND_SETTINGS, "Sound settings").icon(icons::SETTINGS));
        Some((m.theme, items, targets, pids))
    })
    .flatten() else {
        return;
    };
    let picked = crate::popup::show(items, theme);
    // The menu took focus; give it back unless another app was clicked.
    if crate::popup::lost_focus() {
        close();
        return;
    }
    if let Some(h) = with(|m| m.hwnd) {
        crate::winlist::activate(h);
        unsafe {
            let _ = SetFocus(Some(h));
        }
    }
    match picked {
        Some(DEFAULT) => {
            if let Row::Device(d) = row {
                if let Some(id) = with(|m| m.devices.get(d).map(|x| x.id.clone())).flatten() {
                    audio::set_default(&id);
                }
            }
        }
        Some(MUTE) => {
            with(|m| m.toggle_mute(row));
        }
        Some(SOUND_SETTINGS) => {
            close();
            crate::apps::open("ms-settings:sound");
            return;
        }
        Some(FOLLOW) => {
            audio::route_app(&pids, None);
        }
        Some(c @ (RULE_MUTE | RULE_VOL | RULE_DEV | RULE_CLEAR)) => {
            if let Some((key, name, vol, here)) = rule_ctx {
                crate::apprules::edit(&key, &name, |r| match c {
                    RULE_MUTE => {
                        r.mute = if r.mute == Some(true) {
                            None
                        } else {
                            Some(true)
                        }
                    }
                    RULE_VOL => {
                        r.volume = if r.volume == Some(vol) {
                            None
                        } else {
                            Some(vol)
                        }
                    }
                    RULE_DEV => {
                        let same = here
                            .as_ref()
                            .is_some_and(|(_, n)| r.device_name.as_deref() == Some(n));
                        if r.device.is_some() && same {
                            r.device = None;
                            r.device_name = None;
                        } else if let Some((id, n)) = &here {
                            r.device = Some(id.clone());
                            r.device_name = Some(n.clone());
                        }
                    }
                    _ => {
                        r.mute = None;
                        r.volume = None;
                        r.device = None;
                    }
                });
            }
        }
        Some(RULES_PAGE) => {
            close();
            crate::settings::open_rules();
            return;
        }
        Some(n) if n >= PLAY_ON => {
            if let Some(id) = targets.get(n - PLAY_ON) {
                audio::route_app(&pids, Some(id));
            }
        }
        _ => {}
    }
    reload_and_paint();
}

fn reload_and_paint() {
    // A row's right-click menu acts on the row by its place in the list:
    // while it is open the list must not change under it, or Mute and
    // "Play on" could land on another app.
    if crate::popup::is_open() {
        return;
    }
    if with(|m| m.reload()) == Some(true) {
        place();
    }
    paint();
}

fn all_rows() -> Vec<Row> {
    with(|m| m.rows().into_iter().map(|(r, _, _)| r).collect()).unwrap_or_default()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            if !crate::popup::is_open() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            close();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_METER => {
            let _probe = crate::stats::probe("mixer meters");
            let changed = with(|m| {
                let now = m.levels();
                std::mem::replace(&mut m.levels, now) != m.levels
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_RELOAD => {
            let _probe = crate::stats::probe("mixer reload");
            if with(|m| m.dragging.is_none()) == Some(true) {
                reload_and_paint();
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let rows = all_rows();
            let cur = with(|m| m.selected).flatten();
            let idx = cur.and_then(|c| rows.iter().position(|r| *r == c));
            match vk {
                VK_ESCAPE => close(),
                VK_DOWN | VK_UP if !rows.is_empty() => {
                    let n = rows.len();
                    let next = match (idx, vk == VK_DOWN) {
                        (None, true) => 0,
                        (None, false) => n - 1,
                        (Some(i), true) => (i + 1) % n,
                        (Some(i), false) => (i + n - 1) % n,
                    };
                    with(|m| {
                        m.selected = Some(rows[next]);
                        m.show_selected();
                    });
                    paint();
                }
                VK_LEFT | VK_RIGHT => {
                    if let Some(r) = cur {
                        let step = if ctrl { 0.10 } else { 0.02 };
                        with(|m| {
                            let v = m.volume(r) + if vk == VK_RIGHT { step } else { -step };
                            m.set_volume(r, v);
                        });
                        paint();
                    }
                }
                VK_SPACE | VK_M => {
                    if let Some(r) = cur {
                        with(|m| m.toggle_mute(r));
                        paint();
                    }
                }
                VK_RETURN => {
                    if let Some(Row::Device(d)) = cur {
                        if let Some(id) = with(|m| m.devices.get(d).map(|x| x.id.clone())).flatten()
                        {
                            audio::set_default(&id);
                            reload_and_paint();
                        }
                    }
                }
                VK_APPS => {
                    if let Some(r) = cur {
                        row_menu(r);
                    }
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = with(|m| {
                let by = m.coast.step(hwnd)?;
                let moved = m.scroll_by(by);
                if moved {
                    m.hover = None;
                }
                moved.then_some(())
            });
            if moved.flatten().is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let turned = crate::util::wheel_delta(wparam);
            let delta = turned as f32;
            let mut pt = crate::util::lparam_point(lparam);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let changed = with(|m| {
                let s = m.scale();
                let (row, part) = m.hit(pt.x as f32 / s, pt.y as f32 / s)?;
                // Over the name it scrolls, if there is anything to scroll.
                // At the end of the list too: turning on must not change a volume.
                if part == Part::Name && m.max_scroll() > 0.0 {
                    let by = m.coast.turn(hwnd, turned, -delta / 120.0 * APP_H);
                    let moved = m.scroll_by(by);
                    if moved {
                        m.hover = None;
                    }
                    return moved.then_some(());
                }
                let v = m.volume(row) + delta / 120.0 * 0.02;
                m.set_volume(row, v);
                Some(())
            })
            .flatten();
            if changed.is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip(lparam) {
                let hit = with(|m| m.hit(x, y)).flatten();
                if let Some((row, Part::Slider)) = hit {
                    with(|m| {
                        m.dragging = Some(row);
                        m.selected = Some(row);
                        let v = m.slider_value(x);
                        m.set_volume(row, v);
                    });
                    SetCapture(hwnd);
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip(lparam) {
                let changed = with(|m| {
                    if !m.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        m.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    if let Some(row) = m.dragging {
                        let v = m.slider_value(x);
                        m.set_volume(row, v);
                        return true;
                    }
                    let h = m.hit(x, y);
                    std::mem::replace(&mut m.hover, h) != h
                });
                if changed == Some(true) {
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|m| {
                m.tracking = false;
                m.hover = None;
            });
            paint();
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            with(|m| m.dragging = None);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if with(|m| m.dragging.take().is_some()) == Some(true) {
                let _ = ReleaseCapture();
                paint();
                return LRESULT(0);
            }
            if let Some((x, y)) = dip(lparam) {
                if settings_hit(x, y) {
                    close();
                    crate::apps::open("ms-settings:sound");
                    return LRESULT(0);
                }
                match with(|m| m.hit(x, y)).flatten() {
                    Some((row, Part::Mute)) => {
                        with(|m| m.toggle_mute(row));
                    }
                    Some((Row::Device(d), Part::Name)) => {
                        let id = with(|m| {
                            m.devices
                                .get(d)
                                .filter(|x| !x.default)
                                .map(|x| x.id.clone())
                        })
                        .flatten();
                        if let Some(id) = id.filter(|_| audio::can_set_default()) {
                            audio::set_default(&id);
                            reload_and_paint();
                        }
                    }
                    Some((row, _)) => {
                        with(|m| m.selected = Some(row));
                    }
                    None => {}
                }
                paint();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some((x, y)) = dip(lparam) {
                if let Some((row, _)) = with(|m| m.hit(x, y)).flatten() {
                    with(|m| m.selected = Some(row));
                    paint();
                    row_menu(row);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_METER);
            let _ = KillTimer(Some(hwnd), TIMER_RELOAD);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
