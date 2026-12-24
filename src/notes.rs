//! The notification panel that opens from the bell.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notify::{self, Access, Note};
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.Notes";
const WIDTH: f32 = 380.0;
const PAD: f32 = 10.0;
const HEADER_H: f32 = 44.0;
const GROUP_H: f32 = 30.0;
const CARD_H: f32 = 62.0;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Debug, Clone, PartialEq)]
enum Target {
    ClearAll,
    ClearApp(String),
    Dismiss(u32),
    Allow,
    OpenSettings,
    Card(u32),
    CalPrev,
    CalNext,
    CalToday,
    /// A day in the calendar grid (days since 1970).
    CalDay(i64),
    /// Opens Windows' calendar privacy page.
    CalAccess,
}

const CAL_HEAD_H: f32 = 36.0;
const CAL_DOW_H: f32 = 22.0;
const CAL_CELL_H: f32 = 32.0;
const CAL_EVENTS_H: f32 = 96.0;
const WEATHER_H: f32 = 74.0;

struct Panel {
    hwnd: HWND,
    main: HWND,
    surface: Option<Surface>,
    theme: Theme,
    dpi: u32,
    anchor: POINT,
    above: bool,
    work: RECT,
    size: (i32, i32),
    notes: Vec<Note>,
    access: Access,
    loading: bool,
    scroll: f32,
    coast: crate::anim::Coast,
    content_h: f32,
    hover: Option<Target>,
    hover_card: Option<u32>,
    targets: Vec<(RectF, Target)>,
    tracking: bool,
    /// The month shown in the calendar, and the selected day.
    cal_month: (i32, u32),
    cal_sel: i64,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
    /// Last known notification count, for the bell's badge.
    static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn with<R>(f: impl FnOnce(&mut Panel) -> R) -> Option<R> {
    PANEL.with(|p| p.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn count() -> usize {
    COUNT.with(|c| c.get())
}

pub fn is_open() -> bool {
    PANEL.with(|p| p.try_borrow().map_or(true, |p| p.is_some()))
}

/// Refreshes the badge count in the background (only when allowed).
pub fn poll(main: HWND) {
    if notify::access() == Access::Allowed {
        notify::fetch(main);
    }
}

/// Called on WM_BECKON_NOTES: new data, or the consent prompt was answered.
/// Returns true when the bell badge changed.
pub fn on_notes() -> bool {
    let fresh = notify::take();
    let before = count();
    if let Some(n) = &fresh {
        COUNT.with(|c| c.set(n.len()));
        crate::toasts::on_list(n);
    }
    let open = with(|p| {
        p.access = notify::access();
        if let Some(n) = fresh.clone() {
            p.notes = n;
            p.loading = false;
        } else if p.access == Access::Allowed && p.notes.is_empty() && !p.loading {
            // Access was just granted.
            p.loading = true;
            notify::fetch(p.main);
        }
    });
    if open.is_some() {
        layout_and_paint();
    }
    before != count()
}

/// Opens the panel from the bell, or closes it. Without package identity this
/// opens the Windows notification center instead.
pub fn toggle(anchor: POINT, above: bool, theme: Theme, main: HWND) {
    if is_open() {
        close();
        return;
    }
    let _probe = crate::stats::probe("open notifications");
    let access = notify::access();
    if access == Access::NoIdentity {
        crate::system::open_notification_center();
        return;
    }
    let hwnd = match create() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("notification panel failed: {e}");
            crate::system::open_notification_center();
            return;
        }
    };
    let (work, dpi) = unsafe {
        let m = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(m, &mut mi);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcWork, dx.max(96))
    };
    apply_theme(hwnd, theme.dark);
    crate::panel::dress(hwnd);
    PANEL.with(|p| {
        *p.borrow_mut() = Some(Panel {
            hwnd,
            main,
            surface: None,
            theme,
            dpi,
            anchor,
            above,
            work,
            size: (0, 0),
            notes: Vec::new(),
            access,
            loading: access == Access::Allowed,
            scroll: 0.0,
            coast: Default::default(),
            content_h: 0.0,
            hover: None,
            hover_card: None,
            targets: Vec::new(),
            tracking: false,
            cal_month: {
                let (y, m, _) = crate::calendar::today();
                (y, m)
            },
            cal_sel: {
                let (y, m, d) = crate::calendar::today();
                crate::calendar::days_from_civil(y, m, d)
            },
        })
    });
    if access == Access::Allowed {
        notify::fetch(main);
    }
    layout_and_paint();
    let motion = PANEL.with(|p| p.borrow().as_ref()?.surface.as_ref().map(Surface::motion));
    let rise = crate::panel::rise_dressed(hwnd, anchor.y, dpi);
    crate::panel::show(hwnd, SW_SHOW, motion, rise, crate::anim::PANEL_IN_MS);
    crate::winlist::activate(hwnd);
}

pub fn close() {
    crate::app::schedule_trim();
    if let Some(p) = PANEL.with(|p| p.borrow_mut().take()) {
        unsafe {
            let _ = DestroyWindow(p.hwnd);
        }
    }
}

fn create() -> windows::core::Result<HWND> {
    unsafe {
        util::register_class(CLASS, Some(wndproc), Default::default())?;
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            util::pcwstr(&class),
            w!("Beckon notifications"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

fn apply_theme(hwnd: HWND, dark: bool) {
    let v = windows::core::BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &v as *const _ as *const _,
            4,
        );
    }
}

/// Notes grouped by app, apps in order of their newest note.
fn groups(notes: &[Note]) -> Vec<(String, Vec<Note>)> {
    let mut out: Vec<(String, Vec<Note>)> = Vec::new();
    for n in notes {
        match out.iter_mut().find(|(a, _)| *a == n.app) {
            Some((_, v)) => v.push(n.clone()),
            None => out.push((n.app.clone(), vec![n.clone()])),
        }
    }
    out
}

impl Panel {
    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn body_height(&self) -> f32 {
        match self.access {
            Access::Allowed if !self.notes.is_empty() => groups(&self.notes)
                .iter()
                .map(|(_, v)| GROUP_H + v.len() as f32 * (CARD_H + 6.0))
                .sum(),
            _ => 90.0,
        }
    }

    /// Height of the calendar block at the bottom (0 when it's off).
    fn cal_height(&self) -> f32 {
        let o = crate::calendar::options();
        let mut h = 0.0;
        if !o.weather_city.trim().is_empty() {
            h += WEATHER_H;
        }
        if o.calendar {
            h += CAL_HEAD_H + CAL_DOW_H + 6.0 * CAL_CELL_H + 8.0;
            if o.events {
                h += CAL_EVENTS_H;
            }
        }
        if h > 0.0 {
            h + PAD
        } else {
            0.0
        }
    }

    fn layout(&mut self) {
        let s = self.scale();
        let cal_h = self.cal_height();
        self.content_h = PAD + HEADER_H + self.body_height() + PAD;
        let max_h = (self.work.bottom - self.work.top) as f32 * 0.85 / s;
        let hd = (self.content_h + cal_h).min(max_h);
        let (w, h) = ((WIDTH * s).round() as i32, (hd * s).round() as i32);
        let gap = (10.0 * s) as i32;
        let (work, x) = (self.work, self.anchor.x - w / 2);
        let x = crate::util::keep_inside(x, w, work.left, work.right, gap);
        let y = if self.above {
            self.anchor.y - gap - h
        } else {
            self.anchor.y + gap
        };
        let y = crate::util::keep_inside(y, h, work.top, work.bottom, gap);
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
        self.size = (w, h);
        let view = hd - PAD - HEADER_H - cal_h;
        self.scroll = self
            .scroll
            .clamp(0.0, (self.content_h - PAD - HEADER_H - view).max(0.0));
    }

    fn render(&mut self) -> bool {
        let (wp, hp) = self.size;
        if self.surface.is_none() {
            self.surface = Surface::panel(self.hwnd, wp as u32, hp as u32).ok();
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(wp as u32, hp as u32);
        }
        let s = self.scale();
        let (w, h) = (wp as f32 / s, hp as f32 / s);
        let theme = self.theme;
        let panel = if theme.dark {
            Rgba::hex(0x202020, 0.85)
        } else {
            Rgba::hex(0xF7F7F7, 0.88)
        };
        let panel = crate::panel::fill(panel, theme.dark);
        let card_bg = theme.text.with_alpha(if theme.dark { 0.06 } else { 0.05 });
        let mut targets: Vec<(RectF, Target)> = Vec::new();
        let hover = self.hover.clone();
        let hover_card = self.hover_card;
        let (access, loading, scroll) = (self.access, self.loading, self.scroll);
        let grouped = groups(&self.notes);
        let cal_h = self.cal_height();
        let cal_month = self.cal_month;
        let cal_sel = self.cal_sel;
        let hwnd = self.hwnd;
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let ok = surface.draw(self.dpi as f32, |p| {
            let full = RectF::new(0.0, 0.0, w, h);
            p.fill_round_rect(full, 8.0, panel);
            p.stroke_round_rect(full, 8.0, theme.bar_border, 1.0);
            if cal_h > 0.0 {
                draw_calendar(
                    p,
                    RectF::new(PAD, h - cal_h, w - 2.0 * PAD, cal_h - PAD),
                    cal_month,
                    cal_sel,
                    hwnd,
                    &theme,
                    hover.as_ref(),
                    &mut targets,
                );
            }
            p.text(
                "Notifications",
                RectF::new(PAD + 8.0, PAD, 200.0, HEADER_H - 8.0),
                15.0,
                600,
                false,
                theme.text,
            );
            let mut button = |p: &crate::render::Painter, label: &str, r: RectF, t: Target| {
                if hover.as_ref() == Some(&t) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                p.text(label, r, 12.5, 400, true, theme.accent);
                targets.push((r, t));
            };
            if access == Access::Allowed && !grouped.is_empty() {
                button(
                    p,
                    "Clear all",
                    RectF::new(w - PAD - 84.0, PAD + 6.0, 84.0, 28.0),
                    Target::ClearAll,
                );
            }
            let top = PAD + HEADER_H;
            // Notifications end where the calendar block starts.
            let notes_end = h - cal_h;
            let body = RectF::new(PAD, top, w - 2.0 * PAD, notes_end - top - PAD);

            let note = |p: &crate::render::Painter, text: &str| {
                p.text(
                    text,
                    RectF::new(body.x + 8.0, body.y + 4.0, body.w - 16.0, 30.0),
                    13.0,
                    400,
                    false,
                    theme.text_dim,
                );
            };
            match access {
                Access::NotAsked => {
                    note(p, "Let Beckon read your notifications to list them here.");
                    button(
                        p,
                        "Allow",
                        RectF::new(body.x + 8.0, body.y + 42.0, 110.0, 32.0),
                        Target::Allow,
                    );
                }
                Access::Denied => {
                    note(p, "Beckon isn't allowed to read notifications.");
                    button(
                        p,
                        "Open settings",
                        RectF::new(body.x + 8.0, body.y + 42.0, 130.0, 32.0),
                        Target::OpenSettings,
                    );
                }
                Access::NoIdentity => {
                    note(p, "Notifications need the one-time setup (see README).")
                }
                Access::Allowed if grouped.is_empty() => note(
                    p,
                    if loading {
                        "Loading…"
                    } else {
                        "No new notifications"
                    },
                ),
                Access::Allowed => {
                    let mut y = top - scroll;
                    for (app, notes) in &grouped {
                        // Rows scrolled partly under the header are skipped.
                        if y >= top - 0.5 && y + GROUP_H <= notes_end {
                            p.text(
                                app,
                                RectF::new(body.x + 8.0, y, body.w - 60.0, GROUP_H),
                                12.0,
                                600,
                                false,
                                theme.text_dim,
                            );
                            let xr = RectF::new(body.x + body.w - 30.0, y + 3.0, 26.0, 24.0);
                            let t = Target::ClearApp(app.clone());
                            if hover.as_ref() == Some(&t) {
                                p.fill_round_rect(xr, 6.0, theme.hover);
                            }
                            p.glyph('\u{E711}', xr, 10.0, theme.text_dim);
                            targets.push((xr, t));
                        }
                        y += GROUP_H;
                        for n in notes {
                            let r = RectF::new(body.x, y, body.w, CARD_H);
                            y += CARD_H + 6.0;
                            if r.y < top - 0.5 || r.y + r.h > notes_end - 2.0 {
                                continue;
                            }
                            let hot = hover_card == Some(n.id);
                            p.fill_round_rect(r, 6.0, if hot { theme.hover } else { card_bg });
                            let age = notify::age(n.time);
                            let aw = p.measure(&age, 11.0, 400) + 4.0;
                            p.text(
                                &n.title,
                                RectF::new(r.x + 12.0, r.y + 6.0, r.w - 24.0 - aw - 30.0, 22.0),
                                13.0,
                                600,
                                false,
                                theme.text,
                            );
                            p.text(
                                &n.body,
                                RectF::new(r.x + 12.0, r.y + 30.0, r.w - 24.0, 22.0),
                                12.0,
                                400,
                                false,
                                theme.text_dim,
                            );
                            if hot {
                                let xr = RectF::new(r.x + r.w - 32.0, r.y + 5.0, 26.0, 24.0);
                                let t = Target::Dismiss(n.id);
                                if hover.as_ref() == Some(&t) {
                                    p.fill_round_rect(xr, 6.0, theme.pressed);
                                }
                                p.glyph('\u{E711}', xr, 10.0, theme.text);
                                targets.push((xr, t));
                            } else {
                                p.text(
                                    &age,
                                    RectF::new(r.x + r.w - 12.0 - aw, r.y + 6.0, aw, 22.0),
                                    11.0,
                                    400,
                                    false,
                                    theme.text_dim,
                                );
                            }
                            targets.push((r, Target::Card(n.id)));
                        }
                    }
                }
            }
        });
        self.targets = targets;
        ok
    }

    fn hit(&self, x: f32, y: f32) -> (Option<Target>, Option<u32>) {
        let mut target = None;
        let mut card = None;
        for (r, t) in &self.targets {
            if r.contains(x, y) {
                match t {
                    Target::Card(id) => card = card.or(Some(*id)),
                    other => target = target.or(Some(other.clone())),
                }
            }
        }
        (target, card)
    }
}

/// The weather strip, month grid and the selected day's events.
#[allow(clippy::too_many_arguments)]
fn draw_calendar(
    p: &crate::render::Painter,
    area: RectF,
    month: (i32, u32),
    sel: i64,
    notify: HWND,
    theme: &Theme,
    hover: Option<&Target>,
    targets: &mut Vec<(RectF, Target)>,
) {
    use crate::calendar as cal;
    let o = cal::options();
    let card = theme.text.with_alpha(if theme.dark { 0.06 } else { 0.05 });
    let mut y = area.y;
    let (ty, tm, td) = cal::today();
    let today = cal::days_from_civil(ty, tm, td);

    if !o.weather_city.trim().is_empty() {
        let r = RectF::new(area.x, y, area.w, WEATHER_H - 8.0);
        p.fill_round_rect(r, 6.0, card);
        let unit = if o.fahrenheit { "°F" } else { "°C" };
        match cal::weather(&o.weather_city, o.fahrenheit, notify) {
            None => p.text(
                "Loading weather…",
                r.inset(12.0, 0.0),
                12.5,
                400,
                false,
                theme.text_dim,
            ),
            Some(Err(e)) => p.text(
                &format!("Weather unavailable: {e}"),
                r.inset(12.0, 0.0),
                12.0,
                400,
                false,
                theme.text_dim,
            ),
            Some(Ok(wx)) => {
                let (g, what) = cal::describe(wx.code);
                p.glyph(g, RectF::new(r.x + 8.0, r.y, 40.0, r.h), 24.0, theme.text);
                p.text(
                    &format!("{:.0}{unit}", wx.temp),
                    RectF::new(r.x + 50.0, r.y + 8.0, 80.0, 30.0),
                    22.0,
                    600,
                    false,
                    theme.text,
                );
                p.text(
                    &format!("{what} · {}", wx.place),
                    RectF::new(r.x + 50.0, r.y + 38.0, 140.0, 20.0),
                    11.5,
                    400,
                    false,
                    theme.text_dim,
                );
                // Next days, right side.
                let days: Vec<&cal::DayWeather> = wx.days.iter().take(5).collect();
                let col = 42.0;
                let mut x = r.x + r.w - 8.0 - col * days.len() as f32;
                for d in days {
                    let wd = cal::weekday(d.day);
                    let name = if d.day == today {
                        "Today".to_string()
                    } else {
                        cal::day_short(wd)
                    };
                    p.text(
                        &name,
                        RectF::new(x, r.y + 4.0, col, 16.0),
                        10.5,
                        400,
                        true,
                        theme.text_dim,
                    );
                    p.glyph(
                        cal::describe(d.code).0,
                        RectF::new(x, r.y + 20.0, col, 20.0),
                        13.0,
                        theme.text,
                    );
                    p.text(
                        &format!("{:.0}°/{:.0}°", d.max, d.min),
                        RectF::new(x, r.y + 42.0, col, 16.0),
                        10.5,
                        400,
                        true,
                        theme.text,
                    );
                    x += col;
                }
            }
        }
        y += WEATHER_H;
    }
    if !o.calendar {
        return;
    }

    // Header: month name, today, previous / next.
    let (my, mm) = month;
    p.text(
        &format!("{} {my}", cal::month_name(mm)),
        RectF::new(area.x + 8.0, y, area.w - 120.0, CAL_HEAD_H),
        14.0,
        600,
        false,
        theme.text,
    );
    let mut button = |p: &crate::render::Painter, r: RectF, t: Target, glyph: char| {
        if hover == Some(&t) {
            p.fill_round_rect(r, 6.0, theme.hover);
        }
        p.glyph(glyph, r, 11.0, theme.text);
        targets.push((r, t));
    };
    let bw = 30.0;
    button(
        p,
        RectF::new(area.x + area.w - bw, y + 4.0, bw, 28.0),
        Target::CalNext,
        '\u{E70D}',
    );
    button(
        p,
        RectF::new(area.x + area.w - 2.0 * bw, y + 4.0, bw, 28.0),
        Target::CalPrev,
        '\u{E70E}',
    );
    button(
        p,
        RectF::new(area.x + area.w - 3.0 * bw, y + 4.0, bw, 28.0),
        Target::CalToday,
        '\u{E8D1}',
    );
    y += CAL_HEAD_H;

    let first_dow = cal::first_weekday();
    let cw = area.w / 7.0;
    for i in 0..7u32 {
        let wd = (first_dow + i) % 7;
        p.text(
            &cal::day_short(wd),
            RectF::new(area.x + i as f32 * cw, y, cw, CAL_DOW_H),
            11.0,
            400,
            true,
            theme.text_dim,
        );
    }
    y += CAL_DOW_H;

    let first = cal::days_from_civil(my, mm, 1);
    let lead = (cal::weekday(first) + 7 - first_dow) % 7;
    let start = first - lead as i64;
    let events = if o.events {
        Some(cal::events(my, mm, notify))
    } else {
        None
    };
    let has_event = |day: i64| match &events {
        Some(cal::Events::Ready(v)) => v.iter().any(|e| e.day == day),
        _ => false,
    };
    for row in 0..6 {
        for col in 0..7 {
            let day = start + row * 7 + col;
            let (_, dm, dd) = cal::civil_from_days(day);
            let r = RectF::new(
                area.x + col as f32 * cw,
                y + row as f32 * CAL_CELL_H,
                cw,
                CAL_CELL_H,
            );
            let c = RectF::new(r.x + (r.w - 28.0) / 2.0, r.y + 2.0, 28.0, 28.0);
            let t = Target::CalDay(day);
            if day == today {
                p.fill_round_rect(c, 14.0, theme.accent);
            } else if day == sel {
                p.stroke_round_rect(c, 14.0, theme.accent, 1.5);
            } else if hover == Some(&t) {
                p.fill_round_rect(c, 14.0, theme.hover);
            }
            let color = if day == today {
                if theme.dark {
                    Rgba::hex(0x000000, 1.0)
                } else {
                    Rgba::hex(0xFFFFFF, 1.0)
                }
            } else if dm == mm {
                theme.text
            } else {
                theme.text_dim.fade(0.6)
            };
            p.text(
                &dd.to_string(),
                c,
                12.5,
                if day == today { 600 } else { 400 },
                true,
                color,
            );
            if has_event(day) && day != today {
                p.fill_circle(c.x + c.w / 2.0, c.y + c.h - 3.0, 2.0, theme.accent);
            }
            targets.push((r, t));
        }
    }
    y += 6.0 * CAL_CELL_H + 8.0;

    if let Some(ev) = events {
        let r = RectF::new(area.x, y, area.w, CAL_EVENTS_H - 8.0);
        p.fill_round_rect(r, 6.0, card);
        let (sy, sm, sd) = cal::civil_from_days(sel);
        let label = if sel == today {
            "Today".to_string()
        } else {
            format!(
                "{} {sd} {}",
                cal::day_short(cal::weekday(sel)),
                cal::month_name(sm)
            )
        };
        let _ = sy;
        p.text(
            &label,
            RectF::new(r.x + 12.0, r.y + 4.0, r.w - 24.0, 22.0),
            12.0,
            600,
            false,
            theme.text,
        );
        let line = |p: &crate::render::Painter, i: usize, text: &str, dim: bool| {
            p.text(
                text,
                RectF::new(r.x + 12.0, r.y + 26.0 + i as f32 * 20.0, r.w - 24.0, 20.0),
                12.0,
                400,
                false,
                if dim { theme.text_dim } else { theme.text },
            );
        };
        match ev {
            cal::Events::Loading => line(p, 0, "Loading events…", true),
            cal::Events::Unavailable(why) => {
                if why == cal::ACCESS_OFF {
                    line(p, 0, cal::ACCESS_OFF, true);
                } else {
                    line(p, 0, &format!("No calendar events ({why})"), true);
                }
                if why == cal::ACCESS_OFF {
                    targets.push((
                        RectF::new(r.x + 12.0, r.y + 26.0, r.w - 24.0, 20.0),
                        Target::CalAccess,
                    ));
                }
            }
            cal::Events::Ready(list) => {
                let day: Vec<&cal::Event> = list.iter().filter(|e| e.day == sel).collect();
                if day.is_empty() {
                    line(p, 0, "No events", true);
                }
                for (i, e) in day.iter().take(3).enumerate() {
                    let when = if e.all_day {
                        "All day".to_string()
                    } else if let Some(t) = e.until {
                        format!("Until {:02}:{:02}", t / 60, t % 60)
                    } else {
                        format!("{:02}:{:02}", e.minute / 60, e.minute % 60)
                    };
                    let more = if i == 2 && day.len() > 3 {
                        format!("  (+{} more)", day.len() - 3)
                    } else {
                        String::new()
                    };
                    line(p, i, &format!("{when}   {}{more}", e.title), false);
                }
            }
        }
    }
}

fn layout_and_paint() {
    let ok = with(|p| {
        p.layout();
        p.render()
    });
    if ok == Some(false) {
        crate::render::reset_gfx();
        with(|p| p.surface = None);
    }
}

fn act(t: Target) {
    let Some(main) = with(|p| p.main) else { return };
    match t {
        Target::ClearAll => {
            notify::clear(main);
        }
        Target::ClearApp(app) => {
            let ids = with(|p| {
                p.notes
                    .iter()
                    .filter(|n| n.app == app)
                    .map(|n| n.id)
                    .collect()
            })
            .unwrap_or_default();
            with(|p| p.notes.retain(|n| n.app != app));
            notify::remove(main, ids);
        }
        Target::Dismiss(id) => {
            with(|p| p.notes.retain(|n| n.id != id));
            notify::remove(main, vec![id]);
        }
        Target::Allow => notify::request_access(main),
        Target::OpenSettings => {
            close();
            crate::apps::open("ms-settings:privacy-notifications");
            return;
        }
        Target::CalAccess => {
            close();
            crate::apps::open("ms-settings:privacy-calendar");
            return;
        }
        Target::CalPrev | Target::CalNext => {
            with(|p| {
                let (y, m) = p.cal_month;
                p.cal_month = match (t == Target::CalNext, m) {
                    (true, 12) => (y + 1, 1),
                    (true, m) => (y, m + 1),
                    (false, 1) => (y - 1, 12),
                    (false, m) => (y, m - 1),
                };
                // Events are read for the shown month: pick a day in it.
                let (y, m) = p.cal_month;
                let (ty, tm, td) = crate::calendar::today();
                let d = if (ty, tm) == (y, m) { td } else { 1 };
                p.cal_sel = crate::calendar::days_from_civil(y, m, d);
            });
        }
        Target::CalToday => {
            let (y, m, d) = crate::calendar::today();
            with(|p| {
                p.cal_month = (y, m);
                p.cal_sel = crate::calendar::days_from_civil(y, m, d);
            });
        }
        Target::CalDay(day) => {
            let (y, m, _) = crate::calendar::civil_from_days(day);
            with(|p| {
                p.cal_sel = day;
                p.cal_month = (y, m);
            });
        }
        Target::Card(id) => {
            // Windows offers no way to run a toast's action for another app.
            let app_id = with(|p| {
                p.notes
                    .iter()
                    .find(|n| n.id == id)
                    .map(|n| n.app_id.clone())
            })
            .flatten()
            .unwrap_or_default();
            close();
            if crate::shell::active() {
                // As the shell there is no Windows panel to hand the click
                // to: bring up the app that sent the notification instead.
                if !app_id.is_empty() {
                    crate::appgroup::open_app(&app_id);
                }
            } else {
                // Open the Windows panel, where the notification can be clicked.
                crate::system::open_notification_center();
            }
            return;
        }
    }
    layout_and_paint();
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    with(|p| crate::util::lparam_dip(lparam, p.scale()))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_CLOSE => {
            if with(|p| p.hwnd == hwnd) == Some(true) {
                close();
            }
            LRESULT(0)
        }
        crate::calendar::WM_BECKON_CAL => {
            layout_and_paint();
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            close();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip(lparam) {
                let changed = with(|p| {
                    if !p.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        p.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let (t, c) = p.hit(x, y);
                    let changed = t != p.hover || c != p.hover_card;
                    p.hover = t;
                    p.hover_card = c;
                    changed
                });
                if changed == Some(true) {
                    with(|p| p.render());
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.tracking = false;
                p.hover = None;
                p.hover_card = None;
                p.render()
            });
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = with(|p| {
                let by = p.coast.step(hwnd)?;
                p.scroll += by;
                Some(p.scroll)
            });
            if let Some(to) = moved.flatten() {
                layout_and_paint();
                with(|p| {
                    if p.scroll != to {
                        p.coast.stop(); // at the end
                    }
                });
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = crate::util::wheel_delta(wparam);
            let by = with(|p| {
                let by = p.coast.turn(hwnd, delta, -delta as f32 / 120.0 * 48.0);
                p.scroll += by;
                by
            });
            if by.is_some_and(|by| by != 0.0) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some((x, y)) = dip(lparam) {
                let t = with(|p| {
                    let (t, c) = p.hit(x, y);
                    t.or(c.map(Target::Card))
                })
                .flatten();
                if let Some(t) = t {
                    act(t);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
