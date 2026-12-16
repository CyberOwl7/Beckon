//! The notification panel that opens from the bell.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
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
}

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
    content_h: f32,
    hover: Option<Target>,
    hover_card: Option<u32>,
    targets: Vec<(RectF, Target)>,
    tracking: bool,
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
    PANEL.with(|p| p.try_borrow().map(|p| p.is_some()).unwrap_or(true))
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
            content_h: 0.0,
            hover: None,
            hover_card: None,
            targets: Vec::new(),
            tracking: false,
        })
    });
    if access == Access::Allowed {
        notify::fetch(main);
    }
    layout_and_paint();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    crate::winlist::activate(hwnd);
}

pub fn close() {
    if let Some(p) = PANEL.with(|p| p.borrow_mut().take()) {
        unsafe {
            let _ = DestroyWindow(p.hwnd);
        }
    }
}

fn create() -> windows::core::Result<HWND> {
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
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            4,
        );
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let kind: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &kind as *const _ as *const _,
            4,
        );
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

    fn layout(&mut self) {
        let s = self.scale();
        self.content_h = PAD + HEADER_H + self.body_height() + PAD;
        let max_h = (self.work.bottom - self.work.top) as f32 * 0.75 / s;
        let hd = self.content_h.min(max_h);
        let (w, h) = ((WIDTH * s).round() as i32, (hd * s).round() as i32);
        let gap = (10.0 * s) as i32;
        let x = (self.anchor.x - w / 2).clamp(
            self.work.left + gap,
            (self.work.right - w - gap).max(self.work.left),
        );
        let y = if self.above {
            self.anchor.y - gap - h
        } else {
            self.anchor.y + gap
        };
        let y = y.clamp(
            self.work.top + gap,
            (self.work.bottom - h - gap).max(self.work.top),
        );
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
        self.size = (w, h);
        let view = hd - PAD - HEADER_H;
        self.scroll = self
            .scroll
            .clamp(0.0, (self.content_h - PAD - HEADER_H - view).max(0.0));
    }

    fn render(&mut self) -> bool {
        let (wp, hp) = self.size;
        if self.surface.is_none() {
            self.surface = Surface::new(self.hwnd, wp as u32, hp as u32).ok();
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
        let card_bg = theme.text.with_alpha(if theme.dark { 0.06 } else { 0.05 });
        let mut targets: Vec<(RectF, Target)> = Vec::new();
        let hover = self.hover.clone();
        let hover_card = self.hover_card;
        let (access, loading, scroll) = (self.access, self.loading, self.scroll);
        let grouped = groups(&self.notes);
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let ok = surface.draw(self.dpi as f32, |p| {
            let full = RectF::new(0.0, 0.0, w, h);
            p.fill_round_rect(full, 8.0, panel);
            p.stroke_round_rect(full, 8.0, theme.bar_border, 1.0);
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
            let body = RectF::new(PAD, top, w - 2.0 * PAD, h - top - PAD);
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
                        if y >= top - 0.5 && y < h {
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
                            if r.y < top - 0.5 || r.y > h - PAD {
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
        Target::Card(_) => {
            // Windows offers no way to run a toast's action for another app;
            // open the Windows panel where it can be clicked.
            close();
            crate::system::open_notification_center();
            return;
        }
    }
    layout_and_paint();
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    with(|p| (x / p.scale(), y / p.scale()))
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
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32;
            with(|p| p.scroll -= delta / 120.0 * 48.0);
            layout_and_paint();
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
