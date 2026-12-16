//! The bar: one window per monitor, docked (an app bar that reserves space)
//! or floating (a rounded bar above windows with a gap around it).

use std::cell::{Cell, RefCell};

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Globalization::{
    GetDateFormatEx, GetTimeFormatEx, ENUM_DATE_FORMATS_FLAGS, TIME_NOSECONDS,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS,
    ABN_FULLSCREENAPP, ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Action, MenuSection, WM_BECKON_ACTION, WM_BECKON_REBUILD};
use crate::config::{self, BarMode, Edge, TaskScope};
use crate::monitors::{self, Monitor};
use crate::render::{RectF, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.Bar";
const WM_BAR_APPBAR: u32 = WM_APP + 20;
const TIMER_CLOCK: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Beckon,
    Clock,
    /// A task button, by window handle.
    Task(isize),
    /// A tray icon, by its tray id.
    Tray(u64),
    /// The chevron that opens hidden tray icons.
    Overflow,
    Bell,
}

#[derive(Default)]
struct Layout {
    beckon: RectF,
    clock: RectF,
    tasks: Vec<(RectF, isize)>,
    tray: Vec<(RectF, u64)>,
    overflow: Option<RectF>,
    bell: RectF,
}

struct Bar {
    hwnd: HWND,
    monitor: Monitor,
    mode: BarMode,
    edge: Edge,
    rect: RECT,
    surface: Option<Surface>,
    layout: Layout,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    tracking: bool,
    hidden_for_fullscreen: bool,
    time: String,
    date: String,
}

struct Shared {
    cfg: config::Bar,
    main: HWND,
    theme: Theme,
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
    static CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

fn shared<R>(f: impl FnOnce(&Shared) -> R) -> Option<R> {
    SHARED.with(|s| s.borrow().as_ref().map(f))
}

/// Number of live bars.
pub fn count() -> usize {
    BARS.with(|b| b.try_borrow().map(|v| v.len()).unwrap_or(0))
}

/// Destroys every bar and releases the screen space they reserved.
pub fn destroy_all() {
    let bars = BARS.with(|b| std::mem::take(&mut *b.borrow_mut()));
    for bar in bars {
        unregister_appbar(bar.hwnd);
        unsafe {
            let _ = DestroyWindow(bar.hwnd);
        }
    }
}

/// (Re)creates a bar on every monitor whose mode is not Off.
pub fn rebuild(cfg: &config::Bar, main: HWND) {
    destroy_all();
    let theme = Theme::current(cfg.theme, cfg.blur);
    tracing::info!(
        dark = theme.dark,
        blur = cfg.blur,
        transparency = crate::theme::transparency_enabled(),
        "bar theme"
    );
    SHARED.with(|s| {
        *s.borrow_mut() = Some(Shared {
            cfg: cfg.clone(),
            main,
            theme,
        })
    });
    if let Err(e) = register_class() {
        tracing::error!("bar class registration failed: {e}");
        return;
    }
    for monitor in monitors::all() {
        let mode = cfg.mode_for(monitor.number);
        if mode == BarMode::Off {
            continue;
        }
        match create(monitor.clone(), mode, cfg) {
            Ok(bar) => {
                let hwnd = bar.hwnd;
                BARS.with(|b| b.borrow_mut().push(bar));
                paint(hwnd);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            Err(e) => tracing::error!(monitor = monitor.number, "could not create bar: {e}"),
        }
    }
    tracing::info!(bars = count(), "bars built");
}

/// Repaints every bar (the window list or active window changed).
pub fn repaint_all() {
    let hwnds: Vec<HWND> = BARS.with(|b| b.borrow().iter().map(|x| x.hwnd).collect());
    for h in hwnds {
        paint(h);
    }
}

fn register_class() -> windows::core::Result<()> {
    if CLASS_REGISTERED.with(|c| c.get()) {
        return Ok(());
    }
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: util::pcwstr(&class),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }
    }
    CLASS_REGISTERED.with(|c| c.set(true));
    Ok(())
}

fn create(monitor: Monitor, mode: BarMode, cfg: &config::Bar) -> windows::core::Result<Bar> {
    let class = util::wide(CLASS);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            util::pcwstr(&class),
            w!("Beckon Bar"),
            WS_POPUP,
            monitor.rect.left,
            monitor.rect.top,
            1,
            1,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )?
    };
    let corner: DWM_WINDOW_CORNER_PREFERENCE = if mode == BarMode::Floating {
        DWMWCP_ROUND
    } else {
        DWMWCP_DONOTROUND
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
    apply_dark_mode(hwnd);
    if cfg.blur && crate::theme::transparency_enabled() {
        enable_blur(hwnd);
    }
    // Every bar registers as an app bar so it hears about full-screen apps;
    // only docked bars reserve screen space.
    let mut abd = appbar_data(hwnd);
    unsafe {
        SHAppBarMessage(ABM_NEW, &mut abd);
    }
    let mut bar = Bar {
        hwnd,
        monitor,
        mode,
        edge: cfg.edge,
        rect: RECT::default(),
        surface: None,
        layout: Layout::default(),
        hover: None,
        pressed: None,
        tracking: false,
        hidden_for_fullscreen: false,
        time: String::new(),
        date: String::new(),
    };
    bar.position(cfg);
    let (w, h) = (
        bar.rect.right - bar.rect.left,
        bar.rect.bottom - bar.rect.top,
    );
    bar.surface = Some(Surface::new(hwnd, w as u32, h as u32)?);
    bar.update_clock();
    Ok(bar)
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        uCallbackMessage: WM_BAR_APPBAR,
        ..Default::default()
    }
}

fn unregister_appbar(hwnd: HWND) {
    let mut abd = appbar_data(hwnd);
    unsafe {
        SHAppBarMessage(ABM_REMOVE, &mut abd);
    }
}

fn apply_dark_mode(hwnd: HWND) {
    let dark = BOOL::from(shared(|s| s.theme.dark).unwrap_or(true));
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// Blur behind the bar. Two methods exist; which one renders correctly on a
/// DirectComposition window depends on the Windows build, so it can be chosen with
/// the BECKON_BLUR environment variable ("backdrop", the default, or "accent").
fn enable_blur(hwnd: HWND) {
    let method = std::env::var("BECKON_BLUR").unwrap_or_default();
    if method == "accent" {
        enable_accent_blur(hwnd);
    } else {
        enable_backdrop(hwnd);
    }
}

/// Windows 11 system backdrop (acrylic) behind a frame extended over the whole window.
fn enable_backdrop(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
        DWM_SYSTEMBACKDROP_TYPE,
    };
    use windows::Win32::UI::Controls::MARGINS;
    unsafe {
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let kind: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW;
        if let Err(e) = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &kind as *const _ as *const _,
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        ) {
            tracing::warn!("system backdrop unavailable: {e}");
        }
    }
}

/// Blur through the undocumented SetWindowCompositionAttribute accent policy.
fn enable_accent_blur(hwnd: HWND) {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        gradient: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attrib: u32,
        data: *mut core::ffi::c_void,
        size: usize,
    }
    type SetWca = unsafe extern "system" fn(HWND, *mut CompositionData) -> BOOL;
    const WCA_ACCENT_POLICY: u32 = 19;
    const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
    unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
            return;
        };
        let Some(proc) = GetProcAddress(user32, windows::core::s!("SetWindowCompositionAttribute"))
        else {
            return;
        };
        let set: SetWca = std::mem::transmute(proc);
        let mut policy = AccentPolicy {
            state: ACCENT_ENABLE_BLURBEHIND,
            flags: 0,
            gradient: 0,
            animation: 0,
        };
        let mut data = CompositionData {
            attrib: WCA_ACCENT_POLICY,
            data: &mut policy as *mut _ as *mut _,
            size: std::mem::size_of::<AccentPolicy>(),
        };
        let _ = set(hwnd, &mut data);
    }
}

impl Bar {
    fn scale(&self) -> f32 {
        self.monitor.scale()
    }

    /// Computes the window rectangle and, for docked bars, reserves the space.
    fn position(&mut self, cfg: &config::Bar) {
        let s = self.scale();
        let h = (cfg.clamped_height() as f32 * s).round() as i32;
        let m = self.monitor.rect;
        let rect = match self.mode {
            BarMode::Docked | BarMode::Off => {
                let mut abd = appbar_data(self.hwnd);
                abd.uEdge = if self.edge == Edge::Top {
                    ABE_TOP
                } else {
                    ABE_BOTTOM
                };
                abd.rc = m;
                let fix = |rc: &mut RECT| {
                    if self.edge == Edge::Top {
                        rc.bottom = rc.top + h;
                    } else {
                        rc.top = rc.bottom - h;
                    }
                };
                fix(&mut abd.rc);
                unsafe {
                    SHAppBarMessage(ABM_QUERYPOS, &mut abd);
                }
                fix(&mut abd.rc);
                unsafe {
                    SHAppBarMessage(ABM_SETPOS, &mut abd);
                }
                abd.rc
            }
            BarMode::Floating => {
                let work = self.monitor.work;
                let margin = (cfg.floating_margin as f32 * s).round() as i32;
                let avail = (work.right - work.left) - 2 * margin;
                let width = if cfg.floating_max_width > 0 {
                    avail.min((cfg.floating_max_width as f32 * s).round() as i32)
                } else {
                    avail
                };
                let left = work.left + ((work.right - work.left) - width) / 2;
                let top = if self.edge == Edge::Top {
                    work.top + margin
                } else {
                    work.bottom - margin - h
                };
                RECT {
                    left,
                    top,
                    right: left + width,
                    bottom: top + h,
                }
            }
        };
        self.rect = rect;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOACTIVATE,
            );
        }
    }

    fn size_dips(&self) -> (f32, f32) {
        let s = self.scale();
        (
            (self.rect.right - self.rect.left) as f32 / s,
            (self.rect.bottom - self.rect.top) as f32 / s,
        )
    }

    fn update_clock(&mut self) {
        let st = unsafe { GetLocalTime() };
        let mut buf = [0u16; 64];
        let n = unsafe { GetTimeFormatEx(None, TIME_NOSECONDS, Some(&st), None, Some(&mut buf)) };
        self.time = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
        let n = unsafe {
            GetDateFormatEx(
                None,
                ENUM_DATE_FORMATS_FLAGS(0),
                Some(&st),
                w!("ddd d MMM"),
                Some(&mut buf),
                None,
            )
        };
        self.date = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
        // Fire again just after the next minute starts.
        let ms = (60 - st.wSecond as u32) * 1000 - st.wMilliseconds as u32 + 50;
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_CLOCK, ms, None);
        }
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        if let Some((_, h)) = self.layout.tasks.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Task(*h));
        }
        if let Some((_, id)) = self.layout.tray.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Tray(*id));
        }
        if self.layout.overflow.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Overflow);
        }
        if self.layout.bell.contains(x, y) {
            return Some(Hit::Bell);
        }
        if self.layout.beckon.contains(x, y) {
            Some(Hit::Beckon)
        } else if self.layout.clock.contains(x, y) {
            Some(Hit::Clock)
        } else {
            None
        }
    }

    /// Lays out and draws the bar. Returns false on GPU device loss.
    fn render(&mut self) -> bool {
        let Some((cfg, theme)) = shared(|s| (s.cfg.clone(), s.theme)) else {
            return true;
        };
        let (w, h) = self.size_dips();
        let floating = self.mode == BarMode::Floating;
        let pad = 4.0;

        // Left: the Beckon button. Right: the clock.
        let beckon = RectF::new(pad, pad, h - 2.0 * pad, h - 2.0 * pad);
        let two_lines = cfg.show_date && h >= 40.0;
        let clock_text = if cfg.show_date && !two_lines {
            format!("{}   {}", self.date, self.time)
        } else {
            self.time.clone()
        };
        let (time_size, date_size) = if two_lines {
            (12.0, 11.5)
        } else {
            (12.5, 12.5)
        };

        // Center: task buttons for this monitor's windows.
        let tasks: Vec<crate::winlist::WindowInfo> = crate::winlist::windows()
            .into_iter()
            .filter(|t| cfg.task_scope == TaskScope::All || t.monitor == self.monitor.handle)
            .collect();
        let active = crate::winlist::active();
        let (tray_shown, tray_hidden) = if cfg.tray_on_all_monitors
            || self.monitor.rect.left == 0 && self.monitor.rect.top == 0
        {
            crate::tray::icons()
        } else {
            (Vec::new(), Vec::new())
        };
        let has_tray = crate::tray::is_running();
        let origin = (self.rect.left, self.rect.top);
        let scale = self.scale();

        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let hover = self.hover;
        let pressed = self.pressed;
        let date = self.date.clone();
        let mut clock = RectF::default();
        let mut task_rects: Vec<(RectF, isize)> = Vec::new();
        let mut tray_rects: Vec<(RectF, u64)> = Vec::new();
        let mut overflow_rect: Option<RectF> = None;
        let mut bell = RectF::default();
        let ok = surface.draw(self.monitor.dpi as f32, |p| {
            let bg = RectF::new(0.0, 0.0, w, h);
            let radius = if floating { 8.0 } else { 0.0 };
            p.fill_round_rect(bg, radius, theme.bar_bg);
            if floating {
                p.stroke_round_rect(bg, radius, theme.bar_border, 1.0);
            } else {
                let line_y = if self.edge == Edge::Bottom {
                    0.0
                } else {
                    h - 1.0
                };
                p.fill_round_rect(RectF::new(0.0, line_y, w, 1.0), 0.0, theme.bar_border);
            }

            let fill_state = |hit: Hit, r: RectF| {
                if pressed == Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                } else if hover == Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
            };

            fill_state(Hit::Beckon, beckon);
            let (cx, cy) = (beckon.x + beckon.w / 2.0, beckon.y + beckon.h / 2.0);
            p.stroke_circle(cx, cy, beckon.h * 0.27, theme.accent, 1.8);
            p.fill_circle(cx, cy, beckon.h * 0.10, theme.accent);

            let text_w = if two_lines {
                p.measure(&self.time, time_size, 400)
                    .max(p.measure(&date, date_size, 400))
            } else {
                p.measure(&clock_text, time_size, 400)
            };
            let cw = text_w.ceil() + 20.0;
            clock = RectF::new(w - pad - cw, pad, cw, h - 2.0 * pad);
            fill_state(Hit::Clock, clock);

            // Right group, right to left: bell, tray icons, overflow chevron.
            let cell = (h - 2.0 * pad).clamp(24.0, 30.0);
            bell = RectF::new(clock.x - 2.0 - cell, pad, cell, h - 2.0 * pad);
            fill_state(Hit::Bell, bell);
            p.glyph('\u{E7E7}', bell, 14.0, theme.text);
            if crate::notes::count() > 0 {
                p.fill_circle(
                    bell.x + bell.w / 2.0 + 6.0,
                    bell.y + bell.h / 2.0 - 6.0,
                    3.5,
                    theme.accent,
                );
            }
            let mut x = bell.x - 4.0;
            for icon in tray_shown.iter().rev() {
                let r = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
                x -= cell;
                fill_state(Hit::Tray(icon.id), r);
                let ir = RectF::new(
                    r.x + (r.w - 16.0) / 2.0,
                    r.y + (r.h - 16.0) / 2.0,
                    16.0,
                    16.0,
                );
                if let Some(b) = crate::icons::for_hicon(icon.cache_key(), icon.hicon()) {
                    p.bitmap(&b, ir, 1.0);
                }
                crate::tray::set_rect(
                    icon.id,
                    RECT {
                        left: origin.0 + (r.x * scale) as i32,
                        top: origin.1 + (r.y * scale) as i32,
                        right: origin.0 + ((r.x + r.w) * scale) as i32,
                        bottom: origin.1 + ((r.y + r.h) * scale) as i32,
                    },
                );
                tray_rects.push((r, icon.id));
            }
            if has_tray && !tray_hidden.is_empty() {
                let r = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
                x -= cell;
                fill_state(Hit::Overflow, r);
                let up = self.edge == Edge::Bottom;
                p.glyph(
                    if up { '\u{E70E}' } else { '\u{E70D}' },
                    r,
                    11.0,
                    theme.text,
                );
                overflow_rect = Some(r);
            }
            let right_edge = x;

            // The task area sits in the middle of the bar, capped so buttons stay
            // near the center on ultrawide screens.
            let left = beckon.x + beckon.w + 8.0;
            let right = right_edge - 8.0;
            let region = (right - left).max(0.0);
            let area = region.min(cfg.task_area_max_width as f32);
            let n = tasks.len().max(1) as f32;
            let label_min = 96.0;
            let icon_only_w = (h - 2.0 * pad).max(28.0) + 8.0;
            let mut bw = (area / n).min(cfg.task_max_width as f32);
            let labels = cfg.task_labels && bw >= label_min;
            if !labels {
                bw = icon_only_w.min(area / n).max(24.0);
            }
            let total = bw * tasks.len() as f32;
            let start = (w / 2.0 - total / 2.0).clamp(left, (right - total).max(left));
            for (i, t) in tasks.iter().enumerate() {
                let r = RectF::new(start + i as f32 * bw + 1.0, pad, bw - 2.0, h - 2.0 * pad);
                if r.x + r.w > right + 0.5 {
                    break; // out of room
                }
                let hit = Hit::Task(t.hwnd.0 as isize);
                let is_active = active == Some(t.hwnd) && !t.minimized;
                if is_active && hover != Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                fill_state(hit, r);
                let icon = 16.0;
                let ix = if labels {
                    r.x + 8.0
                } else {
                    r.x + (r.w - icon) / 2.0
                };
                let iy = r.y + (r.h - icon) / 2.0;
                let opacity = if t.minimized { 0.6 } else { 1.0 };
                match crate::icons::for_window(t.hwnd) {
                    Some(b) => p.bitmap(&b, RectF::new(ix, iy, icon, icon), opacity),
                    None => p.fill_round_rect(
                        RectF::new(ix, iy, icon, icon),
                        4.0,
                        theme.text_dim.with_alpha(0.4),
                    ),
                }
                if labels {
                    let tx = ix + icon + 8.0;
                    let tr = RectF::new(tx, r.y, (r.x + r.w - 8.0) - tx, r.h);
                    let color = if t.minimized {
                        theme.text_dim
                    } else {
                        theme.text
                    };
                    p.text(&t.title, tr, 12.0, 400, false, color);
                }
                // Running indicator on the screen-edge side: wider and accent-colored when active.
                let (pw, pc) = if is_active {
                    (16.0, theme.accent)
                } else {
                    (6.0, theme.text_dim)
                };
                let py = if self.edge == Edge::Bottom {
                    r.y + r.h - 3.0
                } else {
                    r.y
                };
                p.fill_round_rect(RectF::new(r.x + (r.w - pw) / 2.0, py, pw, 3.0), 1.5, pc);
                task_rects.push((r, t.hwnd.0 as isize));
            }
            if two_lines {
                let half = clock.h / 2.0;
                p.text(
                    &self.time,
                    RectF::new(clock.x, clock.y + 1.0, clock.w, half),
                    time_size,
                    400,
                    true,
                    theme.text,
                );
                p.text(
                    &date,
                    RectF::new(clock.x, clock.y + half - 1.0, clock.w, half),
                    date_size,
                    400,
                    true,
                    theme.text_dim,
                );
            } else {
                p.text(&clock_text, clock, time_size, 400, true, theme.text);
            }
        });
        self.layout = Layout {
            beckon,
            clock,
            tasks: task_rects,
            tray: tray_rects,
            overflow: overflow_rect,
            bell,
        };
        ok
    }

    fn on_click(&self, hit: Hit) {
        let action = match hit {
            Hit::Task(h) => {
                let hwnd = util::isize_to_hwnd(h);
                let minimized = unsafe { IsIconic(hwnd).as_bool() };
                if crate::winlist::active() == Some(hwnd) && !minimized {
                    crate::winlist::minimize(hwnd);
                } else {
                    crate::winlist::activate(hwnd);
                }
                return;
            }
            Hit::Beckon => Action::Menu(MenuSection::Full),
            Hit::Tray(id) => {
                crate::trayui::hide_tip();
                crate::tray::click(id, crate::tray::Click::Left, self.anchor_for(Hit::Tray(id)));
                return;
            }
            Hit::Overflow => {
                let theme = shared(|s| s.theme);
                if let Some(theme) = theme {
                    crate::trayui::toggle_flyout(
                        self.anchor_for(Hit::Overflow),
                        self.edge == Edge::Bottom,
                        theme,
                    );
                }
                return;
            }
            // Windows' own notification center with the calendar.
            Hit::Clock => {
                crate::system::open_notification_center();
                return;
            }
            Hit::Bell => {
                if let Some((theme, main)) = shared(|s| (s.theme, s.main)) {
                    crate::notes::toggle(
                        self.anchor_for(Hit::Bell),
                        self.edge == Edge::Bottom,
                        theme,
                        main,
                    );
                }
                return;
            }
        };
        post_action(action);
    }

    /// Screen point on the bar's inner edge, centered on `hit`; popups open from here.
    fn anchor_for(&self, hit: Hit) -> POINT {
        let r = match hit {
            Hit::Tray(id) => self
                .layout
                .tray
                .iter()
                .find(|(_, i)| *i == id)
                .map(|(r, _)| *r),
            Hit::Overflow => self.layout.overflow,
            Hit::Bell => Some(self.layout.bell),
            Hit::Clock => Some(self.layout.clock),
            _ => None,
        }
        .unwrap_or_default();
        let s = self.scale();
        let y = if self.edge == Edge::Bottom {
            self.rect.top
        } else {
            self.rect.bottom
        };
        POINT {
            x: self.rect.left + ((r.x + r.w / 2.0) * s) as i32,
            y,
        }
    }

    fn covered_by_fullscreen(&self) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_invalid()
                || MonitorFromWindow(fg, MONITOR_DEFAULTTONULL) != self.monitor.handle
            {
                return false;
            }
            let mut class = [0u16; 32];
            let n = GetClassNameW(fg, &mut class) as usize;
            let name = String::from_utf16_lossy(&class[..n]);
            if name == "Progman" || name == "WorkerW" {
                return false; // the desktop is screen-sized but not full screen
            }
            let mut r = RECT::default();
            GetWindowRect(fg, &mut r).is_ok()
                && r.left <= self.monitor.rect.left
                && r.top <= self.monitor.rect.top
                && r.right >= self.monitor.rect.right
                && r.bottom >= self.monitor.rect.bottom
        }
    }
}

fn post_action(action: Action) {
    let main = shared(|s| s.main).unwrap_or_default();
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    let packed = ((p.y as u32 as u64) << 32) | (p.x as u32 as u64);
    unsafe {
        let _ = PostMessageW(
            Some(main),
            WM_BECKON_ACTION,
            WPARAM(action.to_wparam()),
            LPARAM(packed as isize),
        );
    }
}

fn paint(hwnd: HWND) {
    let ok = with_bar(hwnd, |b| b.render()).unwrap_or(true);
    if !ok {
        // Device lost (driver update, GPU reset): rebuild everything from scratch.
        crate::render::reset_gfx();
        let main = shared(|s| s.main).unwrap_or_default();
        unsafe {
            let _ = PostMessageW(Some(main), WM_BECKON_REBUILD, WPARAM(0), LPARAM(0));
        }
    }
}

/// Runs `f` on the bar for `hwnd`. Returns None if the bar is unknown or the
/// bar list is busy (a re-entrant message during SetWindowPos, for example).
fn with_bar<R>(hwnd: HWND, f: impl FnOnce(&mut Bar) -> R) -> Option<R> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        bars.iter_mut().find(|x| x.hwnd == hwnd).map(f)
    })
}

fn dip_point(hwnd: HWND, lparam: LPARAM) -> Option<(f32, f32)> {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    with_bar(hwnd, |b| {
        let s = b.scale();
        (x / s, y / s)
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let changed = with_bar(hwnd, |b| {
                    if !b.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        b.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let h = b.hit(x, y);
                    let changed = std::mem::replace(&mut b.hover, h) != h;
                    let tip = match h {
                        Some(Hit::Tray(id)) if changed => {
                            Some((id, b.anchor_for(Hit::Tray(id)), b.edge == Edge::Bottom))
                        }
                        _ => None,
                    };
                    (changed, h, tip)
                });
                if let Some((changed, h, tip)) = changed {
                    if let Some((id, anchor, above)) = tip {
                        crate::tray::click(id, crate::tray::Click::Hover, anchor);
                        match (crate::tray::tip(id), shared(|s| s.theme)) {
                            (Some(t), Some(theme)) => {
                                crate::trayui::show_tip(&t, anchor, above, theme)
                            }
                            _ => crate::trayui::hide_tip(),
                        }
                    } else if changed && !matches!(h, Some(Hit::Tray(_))) {
                        crate::trayui::hide_tip();
                    }
                    if changed {
                        paint(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::trayui::hide_tip();
            with_bar(hwnd, |b| {
                b.tracking = false;
                b.hover = None;
                b.pressed = None;
            });
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let hit = with_bar(hwnd, |b| {
                    let hit = b.hit(x, y);
                    match hit {
                        Some(Hit::Tray(id)) => Some((id, b.anchor_for(Hit::Tray(id)))),
                        _ => {
                            b.pressed = hit;
                            None
                        }
                    }
                });
                if let Some(Some((id, anchor))) = hit {
                    crate::tray::click(id, crate::tray::Click::Double, anchor);
                }
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                with_bar(hwnd, |b| b.pressed = b.hit(x, y));
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let clicked = with_bar(hwnd, |b| {
                    let hit = b.hit(x, y);
                    let pressed = b.pressed.take();
                    if let Some(h) = hit.filter(|h| Some(*h) == pressed) {
                        b.on_click(h);
                    }
                });
                if clicked.is_some() {
                    paint(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            // Middle click closes a task, or opens the menu on empty bar space.
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                match with_bar(hwnd, |b| b.hit(x, y)) {
                    Some(Some(Hit::Task(h))) => crate::winlist::close(util::isize_to_hwnd(h)),
                    Some(None) => post_action(Action::Menu(MenuSection::Full)),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let hit = with_bar(hwnd, |b| {
                    let hit = b.hit(x, y);
                    (hit, hit.map(|h| b.anchor_for(h)))
                });
                match hit {
                    Some((Some(Hit::Task(h)), _)) => task_menu(hwnd, util::isize_to_hwnd(h)),
                    Some((Some(Hit::Tray(id)), Some(anchor))) => {
                        crate::trayui::hide_tip();
                        crate::tray::click(id, crate::tray::Click::Right, anchor);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CLOCK => {
            with_bar(hwnd, |b| b.update_clock());
            paint(hwnd);
            LRESULT(0)
        }
        WM_BAR_APPBAR => {
            match wparam.0 as u32 {
                ABN_POSCHANGED => {
                    let cfg = shared(|s| s.cfg.clone());
                    if let Some(cfg) = cfg {
                        let resized = with_bar(hwnd, |b| {
                            b.position(&cfg);
                            let (w, h) = (b.rect.right - b.rect.left, b.rect.bottom - b.rect.top);
                            b.surface.as_mut().map(|s| s.resize(w as u32, h as u32))
                        });
                        if let Some(Some(Err(e))) = resized {
                            tracing::error!("bar resize failed: {e}");
                        }
                        paint(hwnd);
                    }
                }
                ABN_FULLSCREENAPP => {
                    let opening = lparam.0 != 0;
                    with_bar(hwnd, |b| {
                        if opening && b.covered_by_fullscreen() {
                            b.hidden_for_fullscreen = true;
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        } else if !opening && b.hidden_for_fullscreen {
                            b.hidden_for_fullscreen = false;
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        }
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Geometry changed: let the main loop rebuild all bars.
            let main = shared(|s| s.main).unwrap_or_default();
            let _ = PostMessageW(Some(main), WM_BECKON_REBUILD, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Right-click menu for a task button.
fn task_menu(bar: HWND, target: HWND) {
    const CMD_MIN: usize = 1;
    const CMD_MAX: usize = 2;
    const CMD_MOVE: usize = 3;
    const CMD_CLOSE: usize = 4;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let minimized = IsIconic(target).as_bool();
        let maximized = IsZoomed(target).as_bool();
        let item = |id: usize, text: &str| {
            let t = util::wide(text);
            let _ = AppendMenuW(menu, MF_STRING, id, util::pcwstr(&t));
        };
        item(CMD_MIN, if minimized { "Restore" } else { "Minimize" });
        item(
            CMD_MAX,
            if maximized {
                "Restore down"
            } else {
                "Maximize"
            },
        );
        if crate::monitors::all().len() > 1 {
            item(CMD_MOVE, "Move to next monitor");
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        item(CMD_CLOSE, "Close window");
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // A popup menu only closes on click-away if its owner is the foreground window.
        let _ = SetForegroundWindow(bar);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            CMD_MIN if minimized => crate::winlist::activate(target),
            CMD_MIN => crate::winlist::minimize(target),
            CMD_MAX => crate::winlist::toggle_maximize(target),
            CMD_MOVE => crate::winlist::move_to_next_monitor(target),
            CMD_CLOSE => crate::winlist::close(target),
            _ => {}
        }
    }
}
