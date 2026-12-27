//! Small popups for the tray: a tooltip and the overflow flyout.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::tray::{self, Click, TrayIcon};
use crate::util;

const TIP_CLASS: &str = "Beckon.Tip";
const FLY_CLASS: &str = "Beckon.TrayFlyout";
const CELL: f32 = 30.0;
const COLS: usize = 6;
const PAD: f32 = 8.0;
/// Line under the icons naming the hovered one.
const FOOTER: f32 = 26.0;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Posted to the flyout when the last open menu closes; wParam 1 = an item
/// was picked (the pointer was inside the menu).
const WM_FLY_MENU_END: u32 = WM_APP + 1;
/// Posted after an icon was dragged out of (or onto) the flyout: reopen it
/// with the new set of icons.
const WM_FLY_REOPEN: u32 = WM_APP + 2;
/// Pointer travel (DIPs) before a press on an icon becomes a drag.
const DRAG_START: f32 = 6.0;
/// A moment after an icon is used (or its menu is dismissed): if nothing came
/// up, the flyout takes focus back so a click outside still closes it.
const TIMER_SETTLE: usize = 1;
/// Stop watching the clicked app for new windows.
const TIMER_WATCH_END: usize = 2;
const SETTLE_MS: u32 = 600;
const WATCH_MS: u32 = 3000;
/// Losing focus this soon after an icon click is the app reacting to it.
const CLICK_GRACE: Duration = Duration::from_secs(2);
/// After an icon's menu is dismissed (Esc, click elsewhere), Windows may
/// bring some other window to the front; that is not the click's doing.
const DISMISS_GRACE: Duration = Duration::from_millis(1500);

pub(crate) struct Popup {
    pub hwnd: HWND,
    pub surface: Option<Surface>,
    pub dpi: u32,
    pub size: (i32, i32),
    pub theme: Theme,
}

impl Popup {
    /// Registers `class` (once) and makes a hidden 1x1 popup window of it.
    pub fn create(class: &str, proc_: WNDPROC, ex: WINDOW_EX_STYLE, theme: Theme) -> Option<Popup> {
        register(class, proc_).ok()?;
        let hwnd = create(class, ex).ok()?;
        Some(Popup {
            hwnd,
            surface: None,
            dpi: 96,
            size: (1, 1),
            theme,
        })
    }

    /// DIPs to pixels.
    pub fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// A mouse message's point in DIPs.
    pub fn dip(&self, lparam: LPARAM) -> (f32, f32) {
        crate::util::lparam_dip(lparam, self.scale())
    }

    /// Shrinks a hidden popup's drawing buffers to 1x1 (memory back to the
    /// system); [`Popup::surface`] grows them again on the next paint.
    pub fn trim(&mut self) {
        if unsafe { IsWindowVisible(self.hwnd).as_bool() } {
            return;
        }
        if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(1, 1);
        }
    }

    /// A handle to fade the popup with, once it has been drawn.
    pub fn motion(&self) -> Option<crate::render::Motion> {
        self.surface.as_ref().map(Surface::motion)
    }

    /// The drawing surface at the popup's size, made or resized as needed.
    pub fn surface(&mut self) -> Option<&Surface> {
        let (w, h) = self.size;
        if self.surface.as_ref().is_some_and(|s| !s.is_current()) {
            // Made on a graphics device that has since been replaced.
            self.surface = None;
        }
        if self.surface.is_none() {
            self.surface = Surface::panel(self.hwnd, w as u32, h as u32).ok();
        } else if let Some(s) = self.surface.as_mut() {
            let _ = s.resize(w as u32, h as u32);
        }
        self.surface.as_ref()
    }
}

struct Flyout {
    popup: Popup,
    icons: Vec<TrayIcon>,
    origin: POINT,
    hover: Option<usize>,
    tracking: bool,
    /// Where it was opened from, to reopen it after a drag changes its icons.
    anchor: POINT,
    above: bool,
    /// An icon pressed (id, screen point); `dragging` once it moved far enough.
    press: Option<(u64, POINT)>,
    dragging: bool,
}

/// What the open flyout watches to decide whether a click "did something":
/// another window coming to the front or showing, or a menu item being picked.
#[derive(Default)]
struct Watch {
    hooks: Vec<HWINEVENTHOOK>,
    /// New windows of the app whose icon was just clicked.
    show: Option<HWINEVENTHOOK>,
    menus: u32,
    menu_rect: Option<RECT>,
    last_click: Option<Instant>,
    /// The app (process id) whose icon was just right-clicked, and when:
    /// while its menu comes up the app may take focus or bring its own
    /// window forward, which does not mean the click opened something.
    right_click: Option<(Instant, u32)>,
    /// When the icon's menu last ended without a pick.
    dismissed: Option<Instant>,
    /// An open menu of the right-clicked app that is not a Win32 menu
    /// (WinForms, Qt): it sends no menu events, so its window is watched.
    custom_menu: Option<(isize, RECT)>,
}

impl Watch {
    fn just_dismissed(&self) -> bool {
        self.dismissed.is_some_and(|t| t.elapsed() < DISMISS_GRACE)
    }

    /// True while focus changes are the menu's doing, not a window the
    /// click opened: an icon menu is open, one was just dismissed, or a
    /// right-click is fresh and `pid` is the app that was right-clicked.
    fn menu_phase(&self, pid: u32) -> bool {
        self.menus > 0
            || self.custom_menu.is_some()
            || self.just_dismissed()
            || self
                .right_click
                .is_some_and(|(t, p)| p == pid && t.elapsed() < CLICK_GRACE)
    }
}

fn pid_of(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

/// In the menu phase (see `Watch::menu_phase`) for this window's app.
fn in_menu_phase(hwnd: HWND) -> bool {
    let pid = pid_of(hwnd);
    WATCH.with(|w| w.try_borrow().is_ok_and(|w| w.menu_phase(pid)))
}

/// A popup with no caption that is a tool or topmost window: how menus
/// that are not Win32 menus look (WinForms, Qt, Chromium/Electron).
fn is_menu_like(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    style & WS_POPUP.0 != 0
        && style & WS_CAPTION.0 != WS_CAPTION.0
        && ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) != 0
}

thread_local! {
    static FLY_HWND: Cell<isize> = const { Cell::new(0) };
    static WATCH: RefCell<Watch> = RefCell::new(Watch::default());
    static TIP: RefCell<Option<Tip>> = const { RefCell::new(None) };
    static TIP_WAITING: RefCell<Option<Waiting>> = const { RefCell::new(None) };
    /// When the last tip went away.
    static TIP_GONE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static FLY: RefCell<Option<Flyout>> = const { RefCell::new(None) };
}

pub(crate) fn register(class: &str, proc_: WNDPROC) -> windows::core::Result<()> {
    util::register_class(class, proc_, CS_DBLCLKS)
}

pub(crate) fn create(class: &str, ex: WINDOW_EX_STYLE) -> windows::core::Result<HWND> {
    unsafe {
        let name = util::wide(class);
        let h = CreateWindowExW(
            ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            util::pcwstr(&name),
            w!("Beckon"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            None,
        )?;
        crate::panel::round(h);
        Ok(h)
    }
}

/// Work area and DPI of the monitor at `p`.
pub(crate) fn monitor_at(p: POINT) -> (RECT, u32) {
    unsafe {
        let m = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(m, &mut mi);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcWork, dx.max(96))
    }
}

/// Places a popup of `w`×`h` pixels centered on `anchor.x`, above the anchor
/// when `above`, else below, kept inside the work area.
pub(crate) fn place(hwnd: HWND, anchor: POINT, above: bool, w: i32, h: i32, gap: i32) -> POINT {
    let (work, _) = monitor_at(anchor);
    let x = crate::util::keep_inside(anchor.x - w / 2, w, work.left, work.right, 4);
    let y = if above {
        anchor.y - gap - h
    } else {
        anchor.y + gap
    };
    let y = crate::util::keep_inside(y, h, work.top, work.bottom, 4);
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
    }
    POINT { x, y }
}

pub(crate) fn panel(theme: &Theme) -> Rgba {
    if theme.dark {
        Rgba::hex(0x2B2B2B, 1.0)
    } else {
        Rgba::hex(0xF9F9F9, 1.0)
    }
}

// ---------- Tooltip ----------

/// How long the pointer rests on a button before its name shows. Right after
/// another name it shows at once.
const TIP_DELAY: u32 = 300;

/// The tooltip. One that goes to another button fades out where it is while
/// the other window comes up over there: a window that moves and its new text
/// can reach the screen a frame apart.
struct Tip {
    popup: Popup,
    other: Option<Popup>,
    /// The text that is up, and where.
    shown: Option<(String, POINT)>,
}

impl Tip {
    fn create(theme: Theme) -> Option<Popup> {
        let ex = WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
        Popup::create(TIP_CLASS, Some(tip_proc), ex, theme)
    }

    /// Gets a window that isn't on the screen if this one is, somewhere else
    /// than at `anchor`.
    fn go_to(&mut self, anchor: POINT) {
        let here = self.shown.as_ref().is_some_and(|(_, at)| *at == anchor);
        let up = unsafe { IsWindowVisible(self.popup.hwnd) }.as_bool();
        if here || !up {
            return;
        }
        let Some(next) = self.other.take().or_else(|| Tip::create(self.popup.theme)) else {
            return;
        };
        // The one before may still be fading out.
        crate::panel::hide(next.hwnd, next.motion());
        let last = std::mem::replace(&mut self.popup, next);
        crate::panel::leave(last.hwnd, last.motion(), crate::anim::TIP_MS);
        self.other = Some(last);
    }
}

/// A name that waits for the pointer to rest: what `show_tip` takes.
struct Waiting {
    text: String,
    anchor: POINT,
    above: bool,
    theme: Theme,
    timer: usize,
}

/// `show_tip` for the button the pointer just came onto, once it rests there.
pub fn name_tip(text: &str, anchor: POINT, above: bool, theme: Theme) {
    let up = TIP.with(|t| {
        t.try_borrow()
            .is_ok_and(|t| t.as_ref().is_some_and(|t| t.shown.is_some()))
    });
    let just_now = TIP_GONE.with(|c| {
        c.get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(TIP_DELAY.into()))
    });
    if up || just_now {
        return show_tip(text, anchor, above, theme);
    }
    forget_waiting();
    let timer = unsafe { SetTimer(None, 0, TIP_DELAY, Some(tip_due)) };
    TIP_WAITING.with(|w| {
        *w.borrow_mut() = Some(Waiting {
            text: text.to_string(),
            anchor,
            above,
            theme,
            timer,
        })
    });
}

fn forget_waiting() -> Option<Waiting> {
    let w = TIP_WAITING.with(|w| w.borrow_mut().take())?;
    let _ = unsafe { KillTimer(None, w.timer) };
    Some(w)
}

unsafe extern "system" fn tip_due(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    if let Some(w) = forget_waiting() {
        show_tip(&w.text, w.anchor, w.above, w.theme);
    }
}

/// Shows `text` near `anchor` (screen pixels), above it when `above`.
pub fn show_tip(text: &str, anchor: POINT, above: bool, theme: Theme) {
    forget_waiting();
    let _probe = crate::stats::probe("tooltip");
    // Its windows live for the whole session: shown, moved, redrawn and
    // hidden, never re-created (a new window plus GPU surface per hover cost
    // more than everything else on hover together).
    let same = TIP.with(|t| {
        let t = t.borrow();
        let shown = t.as_ref().and_then(|t| t.shown.as_ref());
        shown.is_some_and(|(s, _)| s == text)
    });
    if same {
        return;
    }
    if TIP.with(|t| t.borrow().is_none()) {
        let Some(popup) = Tip::create(theme) else {
            return;
        };
        let tip = Tip {
            popup,
            other: None,
            shown: None,
        };
        TIP.with(|t| *t.borrow_mut() = Some(tip));
    }
    let (_, dpi) = monitor_at(anchor);
    let s = dpi as f32 / 96.0;
    let lines: Vec<&str> = text.lines().take(6).collect();
    let tw = crate::render::gfx()
        .and_then(|g| {
            let f = g.text_format(12.0, 400, false)?;
            Some(
                lines
                    .iter()
                    .map(|l| g.measure(l, &f))
                    .fold(0.0f32, f32::max),
            )
        })
        .unwrap_or(120.0)
        .min(420.0);
    let (wd, hd) = (tw.ceil() + 20.0, lines.len().max(1) as f32 * 17.0 + 12.0);
    let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
    TIP.with(|t| {
        // Showing the tip sends messages back to this thread: never panic
        // if one of them finds the tip busy.
        let Ok(mut t) = t.try_borrow_mut() else {
            return;
        };
        let Some(tip) = t.as_mut() else {
            return;
        };
        tip.go_to(anchor);
        let p = &mut tip.popup;
        p.dpi = dpi;
        p.size = (w, h);
        p.theme = theme;
        // Draw first, then move and show: the window never shows the old text
        // at the new place.
        if let Some(surf) = p.surface() {
            surf.draw(dpi as f32, |pt| {
                let r = RectF::new(0.0, 0.0, wd, hd);
                pt.fill_round_rect(r, 6.0, panel(&theme));
                pt.stroke_round_rect(r, 6.0, theme.bar_border, 1.0);
                for (i, l) in lines.iter().enumerate() {
                    pt.text(
                        l,
                        RectF::new(10.0, 6.0 + i as f32 * 17.0, wd - 20.0, 17.0),
                        12.0,
                        400,
                        false,
                        theme.text,
                    );
                }
            });
        }
        place(p.hwnd, anchor, above, w, h, (10.0 * s) as i32);
        crate::panel::show(
            p.hwnd,
            SW_SHOWNOACTIVATE,
            p.motion(),
            0.0,
            crate::anim::TIP_MS,
        );
        tip.shown = Some((text.to_string(), anchor));
    });
}

pub fn hide_tip() {
    forget_waiting();
    TIP.with(|t| {
        if let Ok(mut t) = t.try_borrow_mut() {
            if let Some(Tip {
                popup: p, shown, ..
            }) = t.as_mut()
            {
                if shown.take().is_some() {
                    TIP_GONE.with(|c| c.set(Some(Instant::now())));
                    crate::panel::leave(p.hwnd, p.motion(), crate::anim::TIP_MS);
                }
            }
        }
    });
}

/// Gives a hidden tooltip's drawing buffers back (from the memory trim).
pub fn trim_tip() {
    TIP.with(|t| {
        if let Ok(mut t) = t.try_borrow_mut() {
            if let Some(t) = t.as_mut() {
                t.popup.trim();
                if let Some(p) = t.other.as_mut() {
                    p.trim();
                }
            }
        }
    });
}

unsafe extern "system" fn tip_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------- Overflow flyout ----------

pub fn flyout_open() -> bool {
    FLY.with(|f| f.try_borrow().map_or(true, |f| f.is_some()))
}

/// The overflow flyout's window while it is open.
pub fn flyout_window() -> Option<HWND> {
    FLY.with(|f| f.try_borrow().ok()?.as_ref().map(|f| f.popup.hwnd))
}

/// Opens (or closes, if open) the overflow flyout above or below `anchor`.
pub fn toggle_flyout(anchor: POINT, above: bool, theme: Theme) {
    hide_tip();
    if flyout_open() {
        close_flyout();
        return;
    }
    let _probe = crate::stats::probe("open hidden icons");
    let (_, overflow) = tray::icons();
    if overflow.is_empty() || register(FLY_CLASS, Some(fly_proc)).is_err() {
        return;
    }
    let Ok(hwnd) = create(FLY_CLASS, WINDOW_EX_STYLE(0)) else {
        return;
    };
    let (_, dpi) = monitor_at(anchor);
    let s = dpi as f32 / 96.0;
    let cols = overflow.len().min(COLS);
    let rows = overflow.len().div_ceil(COLS);
    let (wd, hd) = (
        (cols as f32 * CELL + 2.0 * PAD).max(200.0),
        rows as f32 * CELL + 2.0 * PAD + FOOTER,
    );
    let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
    let origin = place(hwnd, anchor, above, w, h, (10.0 * s) as i32);
    FLY.with(|f| {
        *f.borrow_mut() = Some(Flyout {
            popup: Popup {
                hwnd,
                surface: None,
                dpi,
                size: (w, h),
                theme,
            },
            icons: overflow,
            origin,
            hover: None,
            tracking: false,
            anchor,
            above,
            press: None,
            dragging: false,
        })
    });
    paint_flyout();
    let motion = FLY.with(|f| f.borrow().as_ref()?.popup.motion());
    let rise = crate::panel::rise(hwnd, anchor.y, dpi);
    crate::panel::show(hwnd, SW_SHOW, motion, rise, crate::anim::PANEL_IN_MS);
    start_watch(hwnd);
    crate::winlist::activate(hwnd);
}

/// An overflow icon changed: redraw the open flyout with the new pictures.
/// (Its size is set when it opens, so a different icon count waits for the
/// next open.)
pub fn refresh_flyout() {
    if !flyout_open() {
        return;
    }
    let (_, overflow) = tray::icons();
    let same_count = FLY.with(|f| {
        let Ok(mut f) = f.try_borrow_mut() else {
            return false;
        };
        match f.as_mut() {
            Some(f) if f.icons.len() == overflow.len() => {
                f.icons = overflow;
                true
            }
            _ => false,
        }
    });
    if same_count {
        paint_flyout();
    }
}

/// The open flyout's window rectangle, in screen pixels.
pub fn flyout_rect() -> Option<RECT> {
    let hwnd = FLY.with(|f| f.try_borrow().ok()?.as_ref().map(|f| f.popup.hwnd))?;
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(r)
}

/// Its icons changed (one was dragged onto or off the bar): reopen it in place
/// with the new set, or leave it closed if no hidden icons are left.
pub fn reopen_flyout() {
    let Some((anchor, above, theme)) = FLY.with(|f| {
        f.try_borrow()
            .ok()?
            .as_ref()
            .map(|f| (f.anchor, f.above, f.popup.theme))
    }) else {
        return;
    };
    close_flyout();
    toggle_flyout(anchor, above, theme);
}

pub fn close_flyout() {
    stop_watch();
    if let Some(f) = FLY.with(|f| f.borrow_mut().take()) {
        unsafe {
            crate::trail::panel(f.popup.hwnd, false);
            let _ = DestroyWindow(f.popup.hwnd);
        }
    }
}

fn start_watch(fly: HWND) {
    stop_watch();
    FLY_HWND.with(|h| h.set(fly.0 as isize));
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MENUPOPUPSTART, EVENT_SYSTEM_MENUPOPUPEND),
    ];
    let hooks = ranges
        .iter()
        .map(|(a, b)| unsafe {
            SetWinEventHook(*a, *b, None, Some(watch_proc), 0, 0, WINEVENT_OUTOFCONTEXT)
        })
        .filter(|h| !h.is_invalid())
        .collect();
    WATCH.with(|w| w.borrow_mut().hooks = hooks);
}

fn stop_watch() {
    FLY_HWND.with(|h| h.set(0));
    let w = WATCH.with(|w| std::mem::take(&mut *w.borrow_mut()));
    for h in w.hooks.into_iter().chain(w.show) {
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
}

/// Watches the clicked icon's app for a few seconds: a window it shows
/// (its main window, its own flyout) means the click did something.
fn watch_app(fly: HWND, icon_hwnd: isize, right: bool) {
    let pid = pid_of(util::isize_to_hwnd(icon_hwnd));
    let old = WATCH.with(|w| {
        let mut w = w.borrow_mut();
        let now = Instant::now();
        w.last_click = Some(now);
        w.right_click = right.then_some((now, pid));
        w.dismissed = None;
        w.custom_menu = None;
        w.show.take()
    });
    if let Some(h) = old {
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
    if pid != 0 {
        let h = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_HIDE,
                None,
                Some(watch_proc),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if !h.is_invalid() {
            WATCH.with(|w| w.borrow_mut().show = Some(h));
        }
    }
    unsafe {
        SetTimer(Some(fly), TIMER_WATCH_END, WATCH_MS, None);
        SetTimer(Some(fly), TIMER_SETTLE, SETTLE_MS, None);
    }
}

/// A window a person would see as "something opened": visible, not cloaked,
/// not a menu, tooltip or shadow, and not tiny.
fn is_real_window(hwnd: HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    if hwnd.is_invalid() || !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return false;
    }
    let fly = util::isize_to_hwnd(FLY_HWND.with(|h| h.get()));
    if hwnd == fly {
        return false;
    }
    let mut cloaked = 0u32;
    let is_cloaked = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    };
    if is_cloaked {
        return false;
    }
    let class = crate::util::class_name(hwnd);
    if matches!(
        class.as_str(),
        "#32768" | "tooltips_class32" | "SysShadow" | TIP_CLASS
    ) || is_menu_like(hwnd)
    {
        return false;
    }
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r.right - r.left >= 48 && r.bottom - r.top >= 48
}

unsafe extern "system" fn watch_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let fly = util::isize_to_hwnd(FLY_HWND.with(|h| h.get()));
    if fly.is_invalid() || hwnd.is_invalid() || hwnd == fly {
        return;
    }
    match event {
        EVENT_SYSTEM_MENUPOPUPSTART => {
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            WATCH.with(|w| {
                let Ok(mut w) = w.try_borrow_mut() else {
                    return;
                };
                w.menus += 1;
                w.menu_rect = Some(match w.menu_rect {
                    Some(u) => RECT {
                        left: u.left.min(r.left),
                        top: u.top.min(r.top),
                        right: u.right.max(r.right),
                        bottom: u.bottom.max(r.bottom),
                    },
                    None => r,
                });
            });
        }
        EVENT_SYSTEM_MENUPOPUPEND => {
            let picked = WATCH.with(|w| {
                let Ok(mut w) = w.try_borrow_mut() else {
                    return None;
                };
                if w.menus == 0 {
                    return None;
                }
                w.menus -= 1;
                if w.menus > 0 {
                    return None;
                }
                let r = w.menu_rect.take()?;
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                // Esc closes a menu without an action even with the pointer on it.
                let esc = (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0;
                let picked =
                    !esc && p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom;
                // Set here, not when the posted message arrives: the
                // foreground change Windows makes next is handled first.
                if !picked {
                    w.dismissed = Some(Instant::now());
                }
                Some(picked)
            });
            if let Some(picked) = picked {
                let _ = PostMessageW(
                    Some(fly),
                    WM_FLY_MENU_END,
                    WPARAM(picked as usize),
                    LPARAM(0),
                );
            }
        }
        EVENT_OBJECT_HIDE => {
            // The right-clicked app's own (non-Win32) menu went away.
            if id_object != OBJID_WINDOW.0 || id_child != 0 {
                return;
            }
            let picked = WATCH.with(|w| {
                let Ok(mut w) = w.try_borrow_mut() else {
                    return None;
                };
                let (h, r) = w.custom_menu?;
                if h != hwnd.0 as isize {
                    return None;
                }
                w.custom_menu = None;
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                let esc = (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0;
                let picked =
                    !esc && p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom;
                if !picked {
                    w.dismissed = Some(Instant::now());
                }
                Some(picked)
            });
            if let Some(picked) = picked {
                let _ = PostMessageW(
                    Some(fly),
                    WM_FLY_MENU_END,
                    WPARAM(picked as usize),
                    LPARAM(0),
                );
            }
        }
        EVENT_SYSTEM_FOREGROUND | EVENT_OBJECT_SHOW => {
            if event == EVENT_OBJECT_SHOW
                && (id_object != OBJID_WINDOW.0
                    || id_child != 0
                    || GetAncestor(hwnd, GA_ROOT) != hwnd)
            {
                return;
            }
            if event == EVENT_OBJECT_SHOW && is_menu_like(hwnd) {
                // Only the right-clicked app's windows reach here as SHOW.
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                let pid = pid_of(hwnd);
                WATCH.with(|w| {
                    if let Ok(mut w) = w.try_borrow_mut() {
                        if w.right_click.is_some_and(|(_, p)| p == pid) {
                            w.custom_menu = Some((hwnd.0 as isize, r));
                        }
                    }
                });
                return;
            }
            if is_real_window(hwnd) && !in_menu_phase(hwnd) {
                let _ = PostMessageW(Some(fly), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        _ => {}
    }
}

/// Nothing visible came up after an icon was used: take focus back, so a
/// click elsewhere or Esc still closes the flyout. A real window in front
/// means the click opened something, and the flyout goes.
fn settle(fly: HWND) {
    if WATCH.with(|w| {
        let w = w.borrow();
        w.menus > 0 || w.custom_menu.is_some()
    }) {
        return;
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg == fly {
        return;
    }
    // A menu that is not a Win32 menu is up (it sends no menu events):
    // look again later rather than take focus, which would close it.
    if unsafe { IsWindowVisible(fg).as_bool() } && is_menu_like(fg) {
        unsafe {
            SetTimer(Some(fly), TIMER_SETTLE, SETTLE_MS, None);
        }
        return;
    }
    // The menu was just dismissed: whatever Windows put in front, the
    // flyout takes focus back.
    let dismissed = WATCH.with(|w| w.borrow().just_dismissed());
    if !dismissed && is_real_window(fg) && !in_menu_phase(fg) {
        close_flyout();
    } else {
        crate::winlist::activate(fly);
    }
}

fn cell_rect(i: usize) -> RectF {
    RectF::new(
        PAD + (i % COLS) as f32 * CELL,
        PAD + (i / COLS) as f32 * CELL,
        CELL,
        CELL,
    )
}

fn paint_flyout() {
    FLY.with(|f| {
        let Ok(mut f) = f.try_borrow_mut() else {
            return;
        };
        let Some(f) = f.as_mut() else { return };
        let (icons, hover) = (f.icons.clone(), f.hover);
        let s = f.popup.scale();
        let (wd, hd) = (f.popup.size.0 as f32 / s, f.popup.size.1 as f32 / s);
        let theme = f.popup.theme;
        let dpi = f.popup.dpi as f32;
        let origin = f.origin;
        let Some(surf) = f.popup.surface() else {
            return;
        };
        surf.draw(dpi, |p| {
            let r = RectF::new(0.0, 0.0, wd, hd);
            p.fill_round_rect(r, 8.0, panel(&theme));
            p.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
            let label = hover
                .and_then(|i| icons.get(i))
                .map(|i| i.tip.lines().next().unwrap_or("").to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Hidden icons".to_string());
            p.text(
                &label,
                RectF::new(
                    PAD + 4.0,
                    hd - PAD - FOOTER + 2.0,
                    wd - 2.0 * PAD - 8.0,
                    FOOTER - 4.0,
                ),
                12.0,
                400,
                false,
                if hover.is_some() {
                    theme.text
                } else {
                    theme.text_dim
                },
            );
            for (i, icon) in icons.iter().enumerate() {
                let c = cell_rect(i);
                if hover == Some(i) {
                    p.fill_round_rect(c.inset(2.0, 2.0), 6.0, theme.hover);
                }
                let ir = RectF::new(
                    c.x + (c.w - 16.0) / 2.0,
                    c.y + (c.h - 16.0) / 2.0,
                    16.0,
                    16.0,
                );
                if let Some(b) = crate::icons::for_hicon(icon.cache_key(), icon.hicon(), p.px(16.0))
                {
                    p.bitmap(&b, ir, 1.0);
                }
                tray::set_rect(
                    icon.id,
                    RECT {
                        left: origin.x + (c.x * s) as i32,
                        top: origin.y + (c.y * s) as i32,
                        right: origin.x + ((c.x + c.w) * s) as i32,
                        bottom: origin.y + ((c.y + c.h) * s) as i32,
                    },
                );
            }
        });
    });
}

/// The pointer position of a flyout mouse message, in screen pixels.
fn fly_screen_point(lparam: LPARAM) -> POINT {
    let POINT { x, y } = crate::util::lparam_point(lparam);
    let origin = FLY.with(|f| {
        f.try_borrow()
            .ok()
            .and_then(|f| f.as_ref().map(|f| f.origin))
    });
    let o = origin.unwrap_or_default();
    POINT {
        x: o.x + x,
        y: o.y + y,
    }
}

fn fly_hit(lparam: LPARAM) -> Option<(u64, POINT, String)> {
    let (x, y) = crate::util::lparam_xy(lparam);
    FLY.with(|f| {
        let f = f.try_borrow().ok()?;
        let f = f.as_ref()?;
        let s = f.popup.scale();
        let i = f
            .icons
            .iter()
            .enumerate()
            .position(|(i, _)| cell_rect(i).contains(x / s, y / s))?;
        let c = cell_rect(i);
        // Top edge of the cell: tooltips open above it, clear of the pointer.
        let center = POINT {
            x: f.origin.x + ((c.x + c.w / 2.0) * s) as i32,
            y: f.origin.y + (c.y * s) as i32,
        };
        Some((f.icons[i].id, center, f.icons[i].tip.clone()))
    })
}

unsafe extern "system" fn fly_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            // Right after an icon click the app takes focus to react (often a
            // hidden window, then a menu): stay up and let the watch decide.
            // Any other focus loss closes the flyout, as before.
            let (reacting, dismissed) = WATCH.with(|w| {
                let w = w.borrow();
                (
                    w.menus > 0
                        || w.custom_menu.is_some()
                        || w.last_click.is_some_and(|t| t.elapsed() < CLICK_GRACE),
                    w.just_dismissed(),
                )
            });
            let fg = GetForegroundWindow();
            // Just after an icon's menu was dismissed Windows hands focus to
            // some window on its own (often a moment later than the flyout
            // took it back): take it back again. A button held down means the
            // user clicked somewhere, which closes the flyout as usual.
            let pressed = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
                .iter()
                .any(|k| (GetAsyncKeyState(k.0 as i32) as u16 & 0x8000) != 0);
            if dismissed && !pressed {
                let _ = SetTimer(Some(hwnd), TIMER_SETTLE, 50, None);
            } else if !reacting || (is_real_window(fg) && !in_menu_phase(fg)) {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_FLY_MENU_END => {
            if wparam.0 == 1 {
                close_flyout();
            } else {
                let _ = SetTimer(Some(hwnd), TIMER_SETTLE, SETTLE_MS / 2, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SETTLE => {
            let _ = KillTimer(Some(hwnd), TIMER_SETTLE);
            settle(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_WATCH_END => {
            let _ = KillTimer(Some(hwnd), TIMER_WATCH_END);
            if let Some(h) = WATCH.with(|w| w.borrow_mut().show.take()) {
                let _ = UnhookWinEvent(h);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            hide_tip();
            close_flyout();
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            close_flyout();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((id, _, _)) = fly_hit(lparam) {
                if tray::can_move(id) {
                    let pt = fly_screen_point(lparam);
                    FLY.with(|f| {
                        if let Ok(mut f) = f.try_borrow_mut() {
                            if let Some(f) = f.as_mut() {
                                f.press = Some((id, pt));
                                f.dragging = false;
                            }
                        }
                    });
                    SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture lost mid-drag (Esc, another window): cancel the drag.
            let was = FLY.with(|f| {
                let mut f = f.try_borrow_mut().ok()?;
                let f = f.as_mut()?;
                let id = f.press.take().map(|(id, _)| id);
                std::mem::take(&mut f.dragging).then_some(id).flatten()
            });
            if let Some(id) = was {
                crate::bar::tray_drag_over(id, None);
                hide_tip();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE
            if FLY.with(|f| {
                f.try_borrow()
                    .is_ok_and(|f| f.as_ref().is_some_and(|f| f.press.is_some()))
            }) =>
        {
            let pt = fly_screen_point(lparam);
            let drag = FLY.with(|f| {
                let mut f = f.try_borrow_mut().ok()?;
                let f = f.as_mut()?;
                let (id, start) = f.press?;
                if !f.dragging {
                    let s = f.popup.scale();
                    let far = ((pt.x - start.x).abs() as f32).max((pt.y - start.y).abs() as f32);
                    if far < DRAG_START * s {
                        return None;
                    }
                    f.dragging = true;
                    f.hover = None;
                }
                Some((id, f.popup.theme))
            });
            if let Some((id, theme)) = drag {
                if crate::bar::tray_drag_over(id, Some(pt)) {
                    show_tip("Keep on the bar", pt, true, theme);
                } else {
                    hide_tip();
                }
                paint_flyout();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP
            if FLY.with(|f| {
                f.try_borrow()
                    .is_ok_and(|f| f.as_ref().is_some_and(|f| f.press.is_some()))
            }) =>
        {
            let pt = fly_screen_point(lparam);
            let pressed = FLY.with(|f| {
                let mut f = f.try_borrow_mut().ok()?;
                let f = f.as_mut()?;
                let (id, _) = f.press.take()?;
                Some((id, std::mem::take(&mut f.dragging)))
            });
            let _ = ReleaseCapture();
            match pressed {
                Some((id, true)) => {
                    hide_tip();
                    if crate::bar::tray_drop(id, pt) {
                        let _ = PostMessageW(Some(hwnd), WM_FLY_REOPEN, WPARAM(0), LPARAM(0));
                    } else {
                        paint_flyout();
                    }
                    LRESULT(0)
                }
                // Not moved: an ordinary click.
                _ => fly_proc(hwnd, WM_LBUTTONUP, wparam, lparam),
            }
        }
        WM_FLY_REOPEN => {
            reopen_flyout();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let hit = fly_hit(lparam);
            let idx = FLY.with(|f| {
                let mut f = f.try_borrow_mut().ok()?;
                let f = f.as_mut()?;
                if !f.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    f.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                let new = hit
                    .as_ref()
                    .and_then(|(id, _, _)| f.icons.iter().position(|i| i.id == *id));
                let changed = new != f.hover;
                f.hover = new;
                Some((changed, f.popup.theme))
            });
            if let Some((true, theme)) = idx {
                // The hovered icon's tooltip is shown in the flyout's footer.
                let _ = theme;
                if let Some((id, center, _)) = &hit {
                    tray::click(*id, Click::Hover, *center);
                }
                paint_flyout();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            FLY.with(|f| {
                if let Ok(mut f) = f.try_borrow_mut() {
                    if let Some(f) = f.as_mut() {
                        f.hover = None;
                        f.tracking = false;
                    }
                }
            });
            hide_tip();
            paint_flyout();
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_LBUTTONDBLCLK => {
            if let Some((id, center, _)) = fly_hit(lparam) {
                hide_tip();
                let kind = match msg {
                    WM_RBUTTONUP => Click::Right,
                    WM_LBUTTONDBLCLK => Click::Double,
                    _ => Click::Left,
                };
                // The flyout stays up: it closes only once the click opens a
                // window or runs a menu item (see `watch_app`).
                let owner = FLY.with(|f| {
                    let f = f.try_borrow().ok()?;
                    f.as_ref()?
                        .icons
                        .iter()
                        .find(|i| i.id == id)
                        .map(|i| i.hwnd)
                });
                if let Some(owner) = owner {
                    watch_app(hwnd, owner, kind == Click::Right);
                }
                tray::click(id, kind, center);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
