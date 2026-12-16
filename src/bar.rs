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
    ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_FULLSCREENAPP,
    ABN_POSCHANGED, APPBARDATA,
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
/// Slide and resize animation frames.
const TIMER_ANIM: usize = 2;
/// Auto-hide: watches the pointer while the bar hides itself.
const TIMER_POLL: usize = 3;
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
    /// Centered bar: the button listing task icons that did not fit.
    TaskMore,
    /// A shortcut, folder or group pinned to the bar, by index.
    Pin(usize),
    /// The virtual desktop button.
    Desktops,
    /// The compact player: song (opens the app) and its play/pause button.
    MediaInfo,
    MediaPlay,
}

const PLAYER_W: f32 = 200.0;

/// The compact player, if it is on and something is playing.
fn player_shown(cfg: &crate::config::Bar) -> Option<crate::media::NowPlaying> {
    cfg.media_player.then(crate::media::now).flatten()
}

/// Draws the compact player in `r`; returns (info, button) rects.
fn draw_player(
    p: &crate::render::Painter,
    r: RectF,
    np: &crate::media::NowPlaying,
    hover: Option<Hit>,
    theme: &Theme,
) -> (RectF, RectF) {
    let btn = RectF::new(r.x + r.w - r.h, r.y, r.h, r.h);
    let info = RectF::new(r.x, r.y, r.w - r.h, r.h);
    if hover == Some(Hit::MediaInfo) {
        p.fill_round_rect(info, 6.0, theme.hover);
    }
    if hover == Some(Hit::MediaPlay) {
        p.fill_round_rect(btn, 6.0, theme.hover);
    }
    let a = (r.h - 8.0).max(12.0);
    let art = RectF::new(r.x + 4.0, r.y + (r.h - a) / 2.0, a, a);
    match crate::media::art() {
        Some(b) => p.bitmap(&b, art, 1.0),
        None => p.glyph('\u{E8D6}', art, 12.0, theme.text_dim),
    }
    let tx = art.x + art.w + 8.0;
    p.text(
        &np.line(),
        RectF::new(tx, r.y, info.x + info.w - tx - 2.0, r.h),
        12.0,
        400,
        false,
        theme.text,
    );
    p.glyph(
        if np.playing { '\u{E769}' } else { '\u{E768}' },
        btn,
        12.0,
        theme.text,
    );
    (info, btn)
}

/// The virtual desktop button: the current desktop's number in a small frame.
fn draw_desktops(p: &crate::render::Painter, r: RectF, current: usize, theme: &Theme) {
    let s = (r.h * 0.5).round();
    let f = RectF::new(r.x + (r.w - s) / 2.0, r.y + (r.h - s) / 2.0, s, s);
    p.stroke_round_rect(f, 3.0, theme.text_dim, 1.2);
    p.text(&(current + 1).to_string(), f, 10.5, 600, true, theme.text);
}

/// (count, current) when the bar should show the desktop button.
fn desktops_shown(cfg: &crate::config::Bar) -> Option<(usize, usize)> {
    if !cfg.show_desktops {
        return None;
    }
    let (all, cur) = crate::vdesk::list();
    (all.len() > 1).then_some((all.len(), cur))
}

#[derive(Default)]
struct Layout {
    beckon: RectF,
    clock: RectF,
    tasks: Vec<(RectF, isize)>,
    tray: Vec<(RectF, u64)>,
    overflow: Option<RectF>,
    bell: RectF,
    task_more: Option<RectF>,
    pins: Vec<(RectF, usize)>,
    desktops: Option<RectF>,
    /// Compact player: (info, play button).
    player: Option<(RectF, RectF)>,
    /// Windows behind the TaskMore button.
    task_hidden: Vec<isize>,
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
    /// Centered bar: current (animated) and wanted window width, in DIPs.
    cur_w: f32,
    want_w: f32,
    /// Auto-hide: 1.0 fully shown, 0.0 slid away; animates toward `show_target`.
    shown: f32,
    show_target: f32,
    /// Last time the pointer was on the bar (or something held it open).
    last_inside: std::time::Instant,
    /// Where the bar sits when fully shown, in pixels.
    full_rect: RECT,
    placed: bool,
    animating: bool,
    /// Whether the window is currently shown (auto-hide hides it when slid away).
    visible: bool,
}

struct Shared {
    cfg: config::Bar,
    main: HWND,
    theme: Theme,
    /// Shortcuts, folders and groups pinned to the bar (pins.toml).
    pins: Vec<crate::pins::Pin>,
}

/// Re-reads the bar's pins from pins.toml and repaints.
pub fn reload_pins() {
    let pins = crate::pins::Pins::load().bar;
    SHARED.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            if let Some(s) = s.as_mut() {
                s.pins = pins;
            }
        }
    });
    repaint_all();
}

/// Draws a bar pin's icon in `r`.
fn draw_pin(p: &crate::render::Painter, pin: &crate::pins::Pin, r: RectF, theme: &Theme) {
    let ir = RectF::new(
        r.x + (r.w - crate::render::bar_icon()) / 2.0,
        r.y + (r.h - crate::render::bar_icon()) / 2.0,
        crate::render::bar_icon(),
        crate::render::bar_icon(),
    );
    let bmp = if pin.group || crate::pins::is_url(&pin.target) {
        None
    } else {
        crate::icons::for_target(&pin.target, true)
    };
    match bmp {
        Some(b) => p.bitmap(&b, ir, 1.0),
        None if pin.group => p.glyph('\u{E8B7}', r, 15.0, theme.accent),
        None => p.glyph('\u{E8A5}', r, 14.0, theme.text),
    }
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
    static CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    /// Open popups (context menus) that keep auto-hiding bars on screen.
    static HOLD: Cell<u32> = const { Cell::new(0) };
}

/// Keeps auto-hiding bars shown while a popup opened from them is up.
pub fn hold(on: bool) {
    HOLD.with(|h| {
        h.set(if on {
            h.get() + 1
        } else {
            h.get().saturating_sub(1)
        })
    });
}

/// Slides auto-hidden bars back in (a menu hotkey was pressed).
pub fn reveal_all() {
    let hwnds: Vec<HWND> = BARS.with(|b| {
        b.try_borrow_mut()
            .map(|mut v| {
                v.iter_mut()
                    .filter_map(|bar| {
                        bar.last_inside = std::time::Instant::now();
                        bar.reveal().then_some(bar.hwnd)
                    })
                    .collect()
            })
            .unwrap_or_default()
    });
    for h in hwnds {
        paint(h);
    }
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
            pins: crate::pins::Pins::load().bar,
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
            WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_ACCEPTFILES,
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
    let corner: DWM_WINDOW_CORNER_PREFERENCE = if mode != BarMode::Docked {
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
    crate::tray::appbar(ABM_NEW, &mut abd);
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
        cur_w: 300.0,
        want_w: 300.0,
        shown: 1.0,
        show_target: 1.0,
        last_inside: std::time::Instant::now(),
        full_rect: RECT::default(),
        placed: false,
        animating: false,
        visible: true,
    };
    bar.position(cfg);
    if bar.auto_hides(cfg) {
        unsafe {
            SetTimer(Some(hwnd), TIMER_POLL, 100, None);
        }
    }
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
    crate::tray::appbar(ABM_REMOVE, &mut abd);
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
                crate::tray::appbar(ABM_QUERYPOS, &mut abd);
                fix(&mut abd.rc);
                crate::tray::appbar(ABM_SETPOS, &mut abd);
                abd.rc
            }
            BarMode::Centered => {
                let work = self.monitor.work;
                let margin = (cfg.floating_margin as f32 * s).round() as i32;
                let width = (self.cur_w * s).round().max(1.0) as i32;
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
        self.full_rect = rect;
        let mut rect = rect;
        if self.mode != BarMode::Docked && self.shown < 1.0 {
            // Slide toward (and past) the screen edge.
            let travel = if self.edge == Edge::Bottom {
                m.bottom - rect.top
            } else {
                rect.bottom - m.top
            };
            let t = 1.0 - self.shown;
            let eased = t * t * (3.0 - 2.0 * t);
            let off = (eased * travel as f32).round() as i32;
            let off = if self.edge == Edge::Bottom { off } else { -off };
            rect.top += off;
            rect.bottom += off;
        }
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

    fn auto_hides(&self, cfg: &config::Bar) -> bool {
        cfg.auto_hide && matches!(self.mode, BarMode::Centered | BarMode::Floating)
    }

    /// Moves the window to match `cur_w` and `shown`, resizing the surface to fit.
    fn place(&mut self, cfg: &config::Bar) {
        self.position(cfg);
        let (w, h) = (
            self.rect.right - self.rect.left,
            self.rect.bottom - self.rect.top,
        );
        if let Some(Err(e)) = self.surface.as_mut().map(|s| s.resize(w as u32, h as u32)) {
            tracing::error!("bar resize failed: {e}");
        }
    }

    fn start_anim(&mut self) {
        if !self.animating {
            self.animating = true;
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_ANIM, 15, None);
            }
        }
    }

    /// Starts sliding the bar in. Returns true if it was hidden or hiding.
    fn reveal(&mut self) -> bool {
        if self.hidden_for_fullscreen || self.show_target >= 1.0 {
            return false;
        }
        self.show_target = 1.0;
        if !self.visible {
            self.visible = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.start_anim();
        true
    }

    /// One animation frame. Returns false once everything has settled.
    fn anim_step(&mut self, cfg: &config::Bar) -> bool {
        let mut busy = false;
        let dw = self.want_w - self.cur_w;
        if dw.abs() > 0.5 {
            self.cur_w += dw * 0.35;
            if (self.want_w - self.cur_w).abs() <= 0.5 {
                self.cur_w = self.want_w;
            }
            busy = true;
        } else {
            self.cur_w = self.want_w;
        }
        const STEP: f32 = 1.0 / 9.0; // about 135 ms per slide
        if self.shown < self.show_target {
            self.shown = (self.shown + STEP).min(self.show_target);
            busy = true;
        } else if self.shown > self.show_target {
            self.shown = (self.shown - STEP).max(self.show_target);
            busy = true;
        }
        self.place(cfg);
        if self.shown <= 0.0 && self.show_target <= 0.0 && self.visible {
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        if !busy {
            self.animating = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            }
        }
        busy
    }

    /// Auto-hide check, every 100 ms. Returns true if the bar started moving.
    fn poll(&mut self, cfg: &config::Bar) -> bool {
        if !self.auto_hides(cfg) || self.hidden_for_fullscreen {
            return false;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let now = std::time::Instant::now();
        let r = self.full_rect;
        // The strip between the bar and the screen edge counts as inside, so
        // a pointer parked at the very edge keeps the bar up.
        let m = self.monitor.rect;
        let (top, bottom) = if self.edge == Edge::Bottom {
            (r.top - 2, m.bottom)
        } else {
            (m.top, r.bottom + 2)
        };
        let inside = self.show_target > 0.0
            && pt.x >= r.left - 2
            && pt.x < r.right + 2
            && pt.y >= top
            && pt.y < bottom;
        if inside || held() {
            self.last_inside = now;
        }
        let at_edge = pt.x >= m.left
            && pt.x < m.right
            && if self.edge == Edge::Bottom {
                pt.y >= m.bottom - 1 && pt.y < m.bottom
            } else {
                pt.y == m.top
            };
        if self.show_target <= 0.0 {
            let reveal = at_edge || (cfg.smart_hide && !self.overlapped());
            if reveal {
                self.last_inside = now;
                return self.reveal();
            }
            return false;
        }
        let idle = now.duration_since(self.last_inside).as_millis() >= cfg.hide_delay_ms as u128;
        if idle && (!cfg.smart_hide || self.overlapped()) {
            self.show_target = 0.0;
            crate::trayui::hide_tip();
            self.start_anim();
            return true;
        }
        false
    }

    /// Smart hide: does any app window on this monitor cover the bar's spot?
    fn overlapped(&self) -> bool {
        let r = self.full_rect;
        crate::winlist::windows()
            .iter()
            .filter(|t| t.monitor == self.monitor.handle && !t.minimized)
            .any(|t| unsafe {
                let mut w = RECT::default();
                IsWindowVisible(t.hwnd).as_bool()
                    && GetWindowRect(t.hwnd, &mut w).is_ok()
                    && w.left < r.right
                    && w.right > r.left
                    && w.top < r.bottom
                    && w.bottom > r.top
            })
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
        if let Some((_, i)) = self.layout.pins.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Pin(*i));
        }
        if self.layout.desktops.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Desktops);
        }
        if let Some((info, btn)) = self.layout.player {
            if btn.contains(x, y) {
                return Some(Hit::MediaPlay);
            }
            if info.contains(x, y) {
                return Some(Hit::MediaInfo);
            }
        }
        if let Some((_, id)) = self.layout.tray.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Tray(*id));
        }
        if self.layout.overflow.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Overflow);
        }
        if self.layout.task_more.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::TaskMore);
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
        if self.mode == BarMode::Centered {
            return self.render_centered();
        }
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
        let bar_pins = shared(|s| s.pins.clone()).unwrap_or_default();
        let open_pin = crate::folders::open_pin();
        let mut pin_rects: Vec<(RectF, usize)> = Vec::new();
        let desk = desktops_shown(&cfg);
        let mut desk_rect: Option<RectF> = None;
        let player = player_shown(&cfg);
        let mut player_rects: Option<(RectF, RectF)> = None;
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
            if crate::update::available().is_some() {
                p.fill_circle(beckon.x + beckon.w - 6.0, beckon.y + 6.0, 3.5, theme.accent);
            }
            let mut pins_end = beckon.x + beckon.w;
            for (i, pin) in bar_pins.iter().enumerate() {
                let r = RectF::new(pins_end + 2.0, pad, beckon.w, beckon.h);
                pins_end = r.x + r.w;
                if open_pin == Some(i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                } else {
                    fill_state(Hit::Pin(i), r);
                }
                draw_pin(p, pin, r, &theme);
                pin_rects.push((r, i));
            }
            if let Some((_, cur)) = desk {
                let r = RectF::new(pins_end + 2.0, pad, beckon.w, beckon.h);
                pins_end = r.x + r.w;
                fill_state(Hit::Desktops, r);
                draw_desktops(p, r, cur, &theme);
                desk_rect = Some(r);
            }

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
                    r.x + (r.w - crate::render::bar_icon()) / 2.0,
                    r.y + (r.h - crate::render::bar_icon()) / 2.0,
                    crate::render::bar_icon(),
                    crate::render::bar_icon(),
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
            if let Some(np) = &player {
                let r = RectF::new(x - PLAYER_W - 6.0, pad, PLAYER_W, h - 2.0 * pad);
                x = r.x;
                player_rects = Some(draw_player(p, r, np, hover, &theme));
            }
            let right_edge = x;

            // The task area sits in the middle of the bar, capped so buttons stay
            // near the center on ultrawide screens.
            let left = pins_end + 8.0;
            let right = right_edge - 8.0;
            let region = (right - left).max(0.0);
            let area = region.min(cfg.task_area_max_width as f32);
            let n = tasks.len().max(1) as f32;
            let label_min = 96.0;
            let icon_only_w = if cfg.button_width > 0 {
                cfg.button_width as f32
            } else {
                (h - 2.0 * pad).max(28.0) + 8.0
            };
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
                let icon = crate::render::bar_icon();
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
            task_more: None,
            pins: pin_rects,
            desktops: desk_rect,
            player: player_rects,
            task_hidden: Vec::new(),
        };
        ok
    }

    /// The centered pill: everything as icons in one group in the middle of the
    /// edge, as wide as its contents (up to a share of the monitor).
    fn render_centered(&mut self) -> bool {
        let Some((cfg, theme)) = shared(|s| (s.cfg.clone(), s.theme)) else {
            return true;
        };
        let s = self.scale();
        let h = cfg.clamped_height() as f32;
        let pad = 4.0;
        let cell = (h - 2.0 * pad).clamp(20.0, 40.0);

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
        let has_overflow = crate::tray::is_running() && !tray_hidden.is_empty();
        let clock_w = crate::render::gfx()
            .and_then(|g| {
                let f = g.text_format(12.5, 400, true)?;
                Some(g.measure(&self.time, &f))
            })
            .unwrap_or(40.0)
            .ceil()
            + 16.0;

        // Width: Beckon button, tasks, divider, tray, chevron, bell, clock.
        let right_cells = tray_shown.len() + has_overflow as usize + 1;
        let divider = 9.0;
        let bar_pins = shared(|s| s.pins.clone()).unwrap_or_default();
        let open_pin = crate::folders::open_pin();
        let pins_w = if bar_pins.is_empty() {
            0.0
        } else {
            bar_pins.len() as f32 * cell + 4.0
        };
        let desk = desktops_shown(&cfg);
        let desk_w = if desk.is_some() { cell + 4.0 } else { 0.0 };
        let player = player_shown(&cfg);
        let player_w = if player.is_some() {
            PLAYER_W + 6.0
        } else {
            0.0
        };
        let fixed = pad
            + cell
            + 4.0
            + pins_w
            + desk_w
            + player_w
            + divider
            + right_cells as f32 * cell
            + 2.0
            + clock_w
            + pad;
        let mon_w = (self.monitor.rect.right - self.monitor.rect.left) as f32 / s;
        let max_w = mon_w * cfg.centered_max_width_pct.clamp(20, 100) as f32 / 100.0;
        let n = tasks.len();
        let full_task = if cfg.button_width > 0 {
            cfg.button_width as f32
        } else {
            cell + 8.0
        };
        let min_task = cell.min(full_task);
        let avail = (max_w - fixed).max(0.0);
        let (task_w, shown_n, more) = if n as f32 * full_task <= avail {
            (full_task, n, false)
        } else if n as f32 * min_task <= avail {
            (avail / n as f32, n, false)
        } else {
            let k = ((avail - cell) / min_task).floor().max(0.0) as usize;
            (min_task, k.min(n), true)
        };
        let want = (fixed + shown_n as f32 * task_w + if more { cell } else { 0.0 }).round();
        if !self.placed {
            self.placed = true;
            self.cur_w = want;
            self.want_w = want;
            self.place(&cfg);
        } else if (want - self.want_w).abs() > 0.5 {
            self.want_w = want;
            self.start_anim();
        }

        let (w, _) = self.size_dips();
        let x0 = ((w - want) / 2.0).round();
        let origin = (self.rect.left, self.rect.top);
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let hover = self.hover;
        let pressed = self.pressed;
        let edge_bottom = self.edge == Edge::Bottom;
        let time = self.time.clone();
        let mut layout = Layout::default();
        let ok = surface.draw(self.monitor.dpi as f32, |p| {
            let bg = RectF::new(0.0, 0.0, w, h);
            p.fill_round_rect(bg, 8.0, theme.bar_bg);
            p.stroke_round_rect(bg, 8.0, theme.bar_border, 1.0);
            let fill_state = |hit: Hit, r: RectF| {
                if pressed == Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                } else if hover == Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
            };
            let mut x = x0 + pad;

            let beckon = RectF::new(x, pad, cell, cell);
            fill_state(Hit::Beckon, beckon);
            let (cx, cy) = (beckon.x + beckon.w / 2.0, beckon.y + beckon.h / 2.0);
            p.stroke_circle(cx, cy, beckon.h * 0.27, theme.accent, 1.8);
            p.fill_circle(cx, cy, beckon.h * 0.10, theme.accent);
            if crate::update::available().is_some() {
                p.fill_circle(beckon.x + beckon.w - 6.0, beckon.y + 6.0, 3.5, theme.accent);
            }
            layout.beckon = beckon;
            x += cell + 4.0;
            for (i, pin) in bar_pins.iter().enumerate() {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                if open_pin == Some(i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                } else {
                    fill_state(Hit::Pin(i), r);
                }
                draw_pin(p, pin, r, &theme);
                layout.pins.push((r, i));
            }
            if !bar_pins.is_empty() {
                x += 4.0;
            }
            if let Some((_, cur)) = desk {
                let r = RectF::new(x, pad, cell, cell);
                x += cell + 4.0;
                fill_state(Hit::Desktops, r);
                draw_desktops(p, r, cur, &theme);
                layout.desktops = Some(r);
            }

            for t in tasks.iter().take(shown_n) {
                let r = RectF::new(x + 1.0, pad, task_w - 2.0, cell);
                x += task_w;
                let hit = Hit::Task(t.hwnd.0 as isize);
                let is_active = active == Some(t.hwnd) && !t.minimized;
                if is_active && hover != Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                fill_state(hit, r);
                let icon = crate::render::bar_icon();
                let ir = RectF::new(
                    r.x + (r.w - icon) / 2.0,
                    r.y + (r.h - icon) / 2.0,
                    icon,
                    icon,
                );
                let opacity = if t.minimized { 0.6 } else { 1.0 };
                match crate::icons::for_window(t.hwnd) {
                    Some(b) => p.bitmap(&b, ir, opacity),
                    None => p.fill_round_rect(ir, 4.0, theme.text_dim.with_alpha(0.4)),
                }
                let (pw, pc) = if is_active {
                    (12.0, theme.accent)
                } else {
                    (4.0, theme.text_dim)
                };
                let py = if edge_bottom {
                    r.y + r.h - 2.5
                } else {
                    r.y - 0.5
                };
                p.fill_round_rect(RectF::new(r.x + (r.w - pw) / 2.0, py, pw, 3.0), 1.5, pc);
                layout.tasks.push((r, t.hwnd.0 as isize));
            }
            if more {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                fill_state(Hit::TaskMore, r);
                p.glyph('\u{E712}', r, 12.0, theme.text);
                layout.task_more = Some(r);
                layout.task_hidden = tasks[shown_n..].iter().map(|t| t.hwnd.0 as isize).collect();
            }
            if let Some(np) = &player {
                let r = RectF::new(x + 6.0, pad, PLAYER_W, cell);
                x += PLAYER_W + 6.0;
                layout.player = Some(draw_player(p, r, np, hover, &theme));
            }

            p.fill_round_rect(
                RectF::new(x + 4.0, pad + cell * 0.2, 1.0, cell * 0.6),
                0.5,
                theme.bar_border,
            );
            x += divider;

            for icon in &tray_shown {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                fill_state(Hit::Tray(icon.id), r);
                let ir = RectF::new(
                    r.x + (r.w - crate::render::bar_icon()) / 2.0,
                    r.y + (r.h - crate::render::bar_icon()) / 2.0,
                    crate::render::bar_icon(),
                    crate::render::bar_icon(),
                );
                if let Some(b) = crate::icons::for_hicon(icon.cache_key(), icon.hicon()) {
                    p.bitmap(&b, ir, 1.0);
                }
                crate::tray::set_rect(
                    icon.id,
                    RECT {
                        left: origin.0 + (r.x * s) as i32,
                        top: origin.1 + (r.y * s) as i32,
                        right: origin.0 + ((r.x + r.w) * s) as i32,
                        bottom: origin.1 + ((r.y + r.h) * s) as i32,
                    },
                );
                layout.tray.push((r, icon.id));
            }
            if has_overflow {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                fill_state(Hit::Overflow, r);
                p.glyph(
                    if edge_bottom { '\u{E70E}' } else { '\u{E70D}' },
                    r,
                    11.0,
                    theme.text,
                );
                layout.overflow = Some(r);
            }
            let bell = RectF::new(x, pad, cell, cell);
            x += cell + 2.0;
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
            layout.bell = bell;
            let clock = RectF::new(x, pad, clock_w, cell);
            fill_state(Hit::Clock, clock);
            p.text(&time, clock, 12.5, 400, true, theme.text);
            layout.clock = clock;
        });
        self.layout = layout;
        ok
    }

    /// Hover text for a bar item, if it has one (tray icons have their own).
    fn tip_text(&self, hit: Hit) -> Option<String> {
        match hit {
            Hit::Task(h) => {
                let hwnd = util::isize_to_hwnd(h);
                crate::winlist::windows()
                    .into_iter()
                    .find(|t| t.hwnd == hwnd)
                    .map(|t| t.title)
            }
            Hit::Clock if self.mode == BarMode::Centered => Some(self.date.clone()),
            Hit::Beckon => Some("Beckon".into()),
            Hit::Pin(i) => shared(|s| s.pins.get(i).map(|p| p.name.clone())).flatten(),
            Hit::Bell => Some("Notifications".into()),
            Hit::TaskMore => Some(format!("{} more", self.layout.task_hidden.len())),
            Hit::Desktops => {
                let (all, cur) = crate::vdesk::list();
                all.get(cur)
                    .map(|d| format!("{}\nClick for all desktops, scroll to switch", d.name))
            }
            _ => None,
        }
        .filter(|t| !t.is_empty())
    }

    fn on_click(&self, hit: Hit) {
        match hit {
            Hit::Task(h) => {
                let hwnd = util::isize_to_hwnd(h);
                let minimized = unsafe { IsIconic(hwnd).as_bool() };
                if crate::winlist::active() == Some(hwnd) && !minimized {
                    crate::winlist::minimize(hwnd);
                } else {
                    crate::winlist::activate(hwnd);
                }
            }
            Hit::Beckon => {
                post_action_at(Action::Start, self.anchor_for(Hit::Beckon));
            }
            Hit::Pin(i) => {
                let Some((pin, theme)) =
                    shared(|s| s.pins.get(i).cloned().map(|p| (p, s.theme))).flatten()
                else {
                    return;
                };
                crate::trayui::hide_tip();
                if pin.is_folder() {
                    crate::folders::toggle(
                        i,
                        &pin,
                        self.anchor_for(Hit::Pin(i)),
                        self.edge == Edge::Bottom,
                        theme,
                    );
                } else {
                    crate::pins::launch(&pin);
                }
            }
            Hit::TaskMore | Hit::Desktops => {} // handled by the caller, outside the bar borrow
            Hit::MediaPlay => crate::media::command(crate::media::Cmd::PlayPause),
            Hit::MediaInfo => {
                if let Some(np) = crate::media::now() {
                    crate::media::open_app(&np.app);
                }
            }
            Hit::Tray(id) => {
                crate::trayui::hide_tip();
                crate::tray::click(id, crate::tray::Click::Left, self.anchor_for(Hit::Tray(id)));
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
            }
            // Windows' own notification center and calendar don't open while its
            // taskbar is hidden, so the clock opens Beckon's panel like the bell.
            Hit::Clock | Hit::Bell => {
                if let Some((theme, main)) = shared(|s| (s.theme, s.main)) {
                    crate::notes::toggle(
                        self.anchor_for(hit),
                        self.edge == Edge::Bottom,
                        theme,
                        main,
                    );
                }
            }
        }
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
            Hit::Beckon => Some(self.layout.beckon),
            Hit::TaskMore => self.layout.task_more,
            Hit::MediaInfo => self.layout.player.map(|(i, _)| i),
            Hit::MediaPlay => self.layout.player.map(|(_, b)| b),
            Hit::Desktops => self.layout.desktops,
            Hit::Pin(i) => self
                .layout
                .pins
                .iter()
                .find(|(_, k)| *k == i)
                .map(|(r, _)| *r),
            Hit::Task(h) => self
                .layout
                .tasks
                .iter()
                .find(|(_, i)| *i == h)
                .map(|(r, _)| *r),
        }
        .unwrap_or_default();
        let s = self.scale();
        let y = if self.edge == Edge::Bottom {
            self.full_rect.top
        } else {
            self.full_rect.bottom
        };
        POINT {
            x: self.full_rect.left + ((r.x + r.w / 2.0) * s) as i32,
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

/// Something opened from a bar is up, so auto-hiding bars stay shown.
fn held() -> bool {
    HOLD.with(|h| h.get()) > 0
        || crate::trayui::flyout_open()
        || crate::notes::is_open()
        || crate::menu::is_visible()
        || crate::start::is_visible()
        || crate::folders::is_open()
        || crate::preview::is_visible()
        || unsafe { FindWindowW(w!("#32768"), None).is_ok_and(|h| IsWindowVisible(h).as_bool()) }
}

fn post_action(action: Action) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    post_action_at(action, p);
}

fn post_action_at(action: Action, p: POINT) {
    let main = shared(|s| s.main).unwrap_or_default();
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
                    let above = b.edge == Edge::Bottom;
                    let tip = match h {
                        Some(hit) if changed => {
                            let anchor = b.anchor_for(hit);
                            let text = match hit {
                                Hit::Tray(_) => None,
                                Hit::Task(_) if shared(|s| s.cfg.previews).unwrap_or(false) => None,
                                // Titles only where the bar shows none itself.
                                Hit::Task(_)
                                    if b.mode != BarMode::Centered
                                        && shared(|s| s.cfg.task_labels).unwrap_or(true) =>
                                {
                                    None
                                }
                                _ => b.tip_text(hit),
                            };
                            Some((hit, anchor, above, text))
                        }
                        _ => None,
                    };
                    (changed, tip)
                });
                if let Some((changed, tip)) = changed {
                    let previews = shared(|s| s.cfg.previews).unwrap_or(false);
                    let on_task = matches!(tip, Some((Hit::Task(_), ..)));
                    match tip {
                        Some((Hit::Task(h), anchor, above, _)) if previews => {
                            crate::trayui::hide_tip();
                            if let Some(theme) = shared(|s| s.theme) {
                                crate::preview::hover(util::isize_to_hwnd(h), anchor, above, theme);
                            }
                        }
                        Some((Hit::Tray(id), anchor, above, _)) => {
                            crate::tray::click(id, crate::tray::Click::Hover, anchor);
                            match (crate::tray::tip(id), shared(|s| s.theme)) {
                                (Some(t), Some(theme)) => {
                                    crate::trayui::show_tip(&t, anchor, above, theme)
                                }
                                _ => crate::trayui::hide_tip(),
                            }
                        }
                        Some((Hit::Pin(i), anchor, above, text)) => {
                            let hover_open = shared(|s| {
                                s.cfg.folder_open_on_hover
                                    && s.pins.get(i).is_some_and(|p| p.is_folder())
                            })
                            .unwrap_or(false);
                            if hover_open {
                                crate::trayui::hide_tip();
                                if crate::folders::open_pin() != Some(i) {
                                    let pin = shared(|s| s.pins.get(i).cloned()).flatten();
                                    if let (Some(pin), Some(theme)) = (pin, shared(|s| s.theme)) {
                                        crate::folders::toggle(i, &pin, anchor, above, theme);
                                    }
                                }
                            } else if let (Some(text), Some(theme)) = (text, shared(|s| s.theme)) {
                                crate::trayui::show_tip(&text, anchor, above, theme);
                            }
                        }
                        Some((_, anchor, above, Some(text))) => {
                            if let Some(theme) = shared(|s| s.theme) {
                                crate::trayui::show_tip(&text, anchor, above, theme);
                            }
                        }
                        _ if changed => crate::trayui::hide_tip(),
                        _ => {}
                    }
                    if changed && !on_task {
                        crate::preview::leave();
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
            crate::preview::leave();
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
                    let hit = hit.filter(|h| Some(*h) == pressed);
                    if let Some(h) = hit {
                        b.on_click(h);
                    }
                    if matches!(hit, Some(Hit::Task(_))) {
                        crate::preview::hide();
                    }
                    (
                        (hit == Some(Hit::TaskMore)).then(|| b.layout.task_hidden.clone()),
                        hit == Some(Hit::Desktops),
                    )
                });
                if let Some((more, desks)) = clicked {
                    paint(hwnd);
                    if let Some(list) = more {
                        crate::trayui::hide_tip();
                        task_more_menu(hwnd, &list);
                    }
                    if desks {
                        crate::trayui::hide_tip();
                        desktops_menu(hwnd);
                        paint(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // The wheel over the desktop button switches desktops.
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let on = with_bar(hwnd, |b| {
                let s = b.scale();
                b.hit(pt.x as f32 / s, pt.y as f32 / s) == Some(Hit::Desktops)
            });
            if on == Some(true) {
                crate::vdesk::step(if delta > 0 { -1 } else { 1 });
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
                    Some((Some(Hit::Task(h)), _)) => {
                        crate::preview::hide();
                        task_menu(hwnd, util::isize_to_hwnd(h))
                    }
                    Some((Some(Hit::Desktops), _)) => desktops_menu(hwnd),
                    Some((Some(Hit::Beckon), _)) => beckon_menu(hwnd),
                    Some((Some(Hit::Pin(i)), _)) => {
                        crate::trayui::hide_tip();
                        pin_menu(hwnd, i);
                    }
                    Some((Some(Hit::Tray(id)), Some(anchor))) => {
                        crate::trayui::hide_tip();
                        crate::tray::click(id, crate::tray::Click::Right, anchor);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DROPFILES => {
            // Files dropped on the bar are pinned to the start menu.
            use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
            let hdrop = HDROP(wparam.0 as *mut _);
            let mut paths = Vec::new();
            let n = DragQueryFileW(hdrop, u32::MAX, None);
            for i in 0..n {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                DragQueryFileW(hdrop, i, Some(&mut buf));
                paths.push(String::from_utf16_lossy(&buf[..len]));
            }
            let mut pt = POINT::default();
            let _ = windows::Win32::UI::Shell::DragQueryPoint(hdrop, &mut pt);
            DragFinish(hdrop);
            let s = with_bar(hwnd, |b| b.scale()).unwrap_or(1.0);
            let on = with_bar(hwnd, |b| b.hit(pt.x as f32 / s, pt.y as f32 / s)).flatten();
            let group = match on {
                Some(Hit::Pin(i)) => shared(|s| s.pins.get(i).is_some_and(|p| p.group))
                    .unwrap_or(false)
                    .then_some(i),
                _ => None,
            };
            if let Some(g) = group {
                // Dropped on a group: the files join it.
                let mut pins = crate::pins::Pins::load();
                if let Some(grp) = pins.bar.get_mut(g) {
                    for path in &paths {
                        grp.items.push(crate::pins::for_path(path));
                    }
                    pins.save();
                }
                reload_pins();
            } else {
                let added = crate::pins::pin_paths_to_start(&paths);
                tracing::info!(added, "files dropped on the bar pinned to Start");
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            if let Some(cfg) = shared(|s| s.cfg.clone()) {
                with_bar(hwnd, |b| b.anim_step(&cfg));
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_POLL => {
            if let Some(cfg) = shared(|s| s.cfg.clone()) {
                if with_bar(hwnd, |b| b.poll(&cfg)) == Some(true) {
                    paint(hwnd);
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
                        with_bar(hwnd, |b| b.place(&cfg));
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
                            if b.visible {
                                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                            }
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
    const CMD_PIN: usize = 5;
    const CMD_DESK: usize = 100;
    let exe = crate::icons::exe_path(target);
    let pinned = exe
        .as_deref()
        .is_some_and(|e| crate::pins::Pins::load().is_start_pinned(e));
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
        if exe.is_some() && !pinned {
            item(CMD_PIN, "Pin to Start");
        }
        let (desks, cur_desk) = crate::vdesk::list();
        if desks.len() > 1 {
            if let Ok(sub) = CreatePopupMenu() {
                for (i, d) in desks.iter().enumerate() {
                    let t = util::wide(&d.name.replace('&', "&&"));
                    let flags = if i == cur_desk {
                        MF_STRING | MF_GRAYED
                    } else {
                        MF_STRING
                    };
                    let _ = AppendMenuW(sub, flags, CMD_DESK + i, util::pcwstr(&t));
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("Move to desktop"));
            }
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        item(CMD_CLOSE, "Close window");
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // A popup menu only closes on click-away if its owner is the foreground window.
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            CMD_MIN if minimized => crate::winlist::activate(target),
            CMD_MIN => crate::winlist::minimize(target),
            CMD_MAX => crate::winlist::toggle_maximize(target),
            CMD_MOVE => crate::winlist::move_to_next_monitor(target),
            CMD_CLOSE => crate::winlist::close(target),
            CMD_PIN => {
                if let Some(e) = exe {
                    crate::pins::pin_paths_to_start(&[e]);
                }
            }
            n if n >= CMD_DESK => {
                if let Err(e) = crate::vdesk::move_window(target, n - CMD_DESK) {
                    crate::install::show_message(&e);
                }
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Lists virtual desktops; picking one switches to it.
fn desktops_menu(bar: HWND) {
    const NEW: usize = 1;
    const BASE: usize = 100;
    let (desks, cur) = crate::vdesk::list();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, d) in desks.iter().enumerate() {
            let t = util::wide(&d.name.replace('&', "&&"));
            let flags = if i == cur {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, BASE + i, util::pcwstr(&t));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, NEW, w!("New desktop"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            NEW => crate::vdesk::create(),
            n if n >= BASE => crate::vdesk::switch_to(n - BASE),
            _ => {}
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    const UPDATE: usize = 6;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let update = crate::update::available();
        if let Some(u) = &update {
            let t = util::wide(&format!("Update Beckon to {}", u.version));
            let _ = AppendMenuW(menu, MF_STRING, UPDATE, util::pcwstr(&t));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        }
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            UPDATE => {
                if let Some(u) = update {
                    crate::update::install(u);
                }
            }
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Lists virtual desktops; picking one switches to it.
fn desktops_menu(bar: HWND) {
    const NEW: usize = 1;
    const BASE: usize = 100;
    let (desks, cur) = crate::vdesk::list();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, d) in desks.iter().enumerate() {
            let t = util::wide(&d.name.replace('&', "&&"));
            let flags = if i == cur {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, BASE + i, util::pcwstr(&t));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, NEW, w!("New desktop"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            NEW => crate::vdesk::create(),
            n if n >= BASE => crate::vdesk::switch_to(n - BASE),
            _ => {}
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Lists virtual desktops; picking one switches to it.
fn desktops_menu(bar: HWND) {
    const NEW: usize = 1;
    const BASE: usize = 100;
    let (desks, cur) = crate::vdesk::list();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, d) in desks.iter().enumerate() {
            let t = util::wide(&d.name.replace('&', "&&"));
            let flags = if i == cur {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, BASE + i, util::pcwstr(&t));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, NEW, w!("New desktop"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            NEW => crate::vdesk::create(),
            n if n >= BASE => crate::vdesk::switch_to(n - BASE),
            _ => {}
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PIN_FOLDER, w!("Pin a folder to the bar…"));
        let _ = AppendMenuW(menu, MF_STRING, NEW_GROUP, w!("New group on the bar"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
            PIN_FOLDER => {
                if let Some(path) = crate::settings::pick(bar, true) {
                    let mut pins = crate::pins::Pins::load();
                    if pins.add_bar(crate::pins::for_path(&path)) {
                        pins.save();
                    }
                    reload_pins();
                }
            }
            NEW_GROUP => {
                let mut pins = crate::pins::Pins::load();
                pins.new_group();
                pins.save();
                reload_pins();
                crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
            }
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize) {
    const OPEN: usize = 1;
    const EDIT: usize = 2;
    const UNPIN: usize = 3;
    const LEFT: usize = 4;
    const RIGHT: usize = 5;
    let Some((pin, count, main)) = shared(|s| {
        s.pins
            .get(index)
            .cloned()
            .map(|p| (p, s.pins.len(), s.main))
    })
    .flatten() else {
        return;
    };
    let real_folder = !pin.group && std::path::Path::new(&pin.target).is_dir();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        if real_folder {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open folder"));
        } else if !pin.group {
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Open"));
        }
        let _ = AppendMenuW(menu, MF_STRING, EDIT, w!("Edit"));
        if index > 0 {
            let _ = AppendMenuW(menu, MF_STRING, LEFT, w!("Move left"));
        }
        if index + 1 < count {
            let _ = AppendMenuW(menu, MF_STRING, RIGHT, w!("Move right"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, UNPIN, w!("Unpin from the bar"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let cmd = cmd.0 as usize;
        match cmd {
            OPEN => crate::pins::launch(&pin),
            EDIT => crate::settings::open_pins(main),
            UNPIN | LEFT | RIGHT => {
                let mut pins = crate::pins::Pins::load();
                if index < pins.bar.len() {
                    match cmd {
                        UNPIN => {
                            pins.bar.remove(index);
                        }
                        LEFT => pins.bar.swap(index, index - 1),
                        _ => pins.bar.swap(index, index + 1),
                    }
                    pins.save();
                }
                crate::folders::close_all();
                reload_pins();
            }
            _ => {}
        }
    }
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    let windows = crate::winlist::windows();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, h) in hidden.iter().enumerate() {
            let hwnd = util::isize_to_hwnd(*h);
            let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
                continue;
            };
            let mut title: String = t.title.chars().take(60).collect();
            if title.is_empty() {
                title = t.exe.clone();
            }
            let text = util::wide(&title.replace('&', "&&"));
            let _ = AppendMenuW(menu, MF_STRING, i + 1, util::pcwstr(&text));
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(h) = (cmd.0 as usize).checked_sub(1).and_then(|i| hidden.get(i)) {
            crate::winlist::activate(util::isize_to_hwnd(*h));
        }
    }
}

/// Right-click menu for the Beckon button.
fn beckon_menu(bar: HWND) {
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Beckon settings"));
        let _ = AppendMenuW(menu, MF_STRING, MENU, w!("Open the cursor menu"));
        let _ = AppendMenuW(menu, MF_STRING, PINS, w!("Edit pins.toml"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(bar);
        hold(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            bar,
            None,
        );
        hold(false);
        let _ = PostMessageW(Some(bar), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            SETTINGS => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
            MENU => post_action(Action::Menu(MenuSection::Full)),
            PINS => crate::apps::open(
                &crate::paths::config_dir()
                    .join("pins.toml")
                    .to_string_lossy(),
            ),
            _ => {}
        }
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars
            .iter()
            .position(|x| {
                let m = x.monitor.rect;
                pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
            })
            .unwrap_or(0);
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let x = r.left + ((bar.layout.beckon.x + bar.layout.beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(POINT { x, y })
    })
}
