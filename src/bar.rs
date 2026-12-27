//! The bar: one window per monitor, docked (an app bar that reserves space)
//! or floating (a rounded bar above windows with a gap around it).

use std::cell::{Cell, RefCell};
use std::sync::{Mutex, MutexGuard};

use windows::core::{w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Globalization::{
    GetDateFormatEx, GetTimeFormatEx, DATE_LONGDATE, ENUM_DATE_FORMATS_FLAGS, TIME_NOSECONDS,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, MonitorFromWindow, SetWindowRgn, HMONITOR,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_FULLSCREENAPP,
    ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::anim::{self, Curve, Run};
use crate::app::{Action, MenuSection, WM_BECKON_REBUILD};
use crate::battery::Battery;
use crate::config::{self, BarMode, Edge, TaskScope};
use crate::glide::Glide;
use crate::monitors::{self, Monitor};
use crate::render::{Mark, RectF, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.Bar";
const WM_BAR_APPBAR: u32 = WM_APP + 20;
/// Posted when a bar is shown again: paint it if it skipped paints while hidden.
const WM_BAR_SHOWN: u32 = WM_APP + 21;
/// Posted to a bar when the free part of a screen changed.
const WM_BAR_WORK_AREA: u32 = WM_APP + 22;
const TIMER_CLOCK: usize = 1;
/// Posted to a bar whose slide can start: what it shows is up to date by now.
const WM_BAR_SLIDE: u32 = WM_APP + 23;
/// Posted to a sleeping bar by the mouse hook: a `Woken` in wParam, the
/// pointer's place in lParam.
const WM_BAR_WAKE: u32 = WM_APP + 24;
/// The end of a slide.
const TIMER_ANIM: usize = 2;
/// Auto-hide: watches the pointer while the bar hides itself.
const TIMER_POLL: usize = 3;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Samples the performance widget (when it's on).
const TIMER_PERF: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// The volume icon: click opens the mixer.
    Volume,
    /// A battery level, by its place among those on the bar.
    Battery(usize),
    /// Centered bar: the button listing task icons that did not fit.
    TaskMore,
    /// A shortcut, folder or group pinned to the bar, by index.
    Pin(usize),
    /// The virtual desktop button.
    Desktops,
    /// The compact player: song (opens the app), its play/pause button, and the
    /// "+2" that lists the other apps' media.
    MediaInfo,
    MediaPlay,
    MediaMore,
    /// The performance widget (CPU, GPU, RAM).
    Perf,
    /// The microphone/camera in-use indicator.
    Privacy,
    /// Beckon's own settings window, next to the clock while it is open.
    Settings,
}

/// The centered bar itself and the line on it, among the things that glide.
const PILL: u64 = 1;
const DIVIDER: u64 = 2;

/// What `hit` is called among the things that glide. (Not for pins: their
/// index is their place, see `pin_spot`.)
fn spot(hit: Hit) -> u64 {
    key_of(&hit)
}

fn pin_spot(pin: &crate::pins::Pin) -> u64 {
    key_of(&(&pin.target, &pin.name))
}

fn battery_spot(b: &Battery) -> u64 {
    key_of(&("battery", &b.name))
}

fn key_of(what: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    what.hash(&mut h);
    h.finish()
}

/// How small a pressed button's icon gets.
const PRESSED: f32 = 0.86;

/// Buttons whose icon shrinks while pressed. (Not the ones that are text.)
fn gives_way(hit: Hit) -> bool {
    !matches!(
        hit,
        Hit::Clock
            | Hit::Perf
            | Hit::Privacy
            | Hit::Battery(_)
            | Hit::MediaInfo
            | Hit::MediaPlay
            | Hit::MediaMore
    )
}

/// How large `hit`'s icon is drawn.
fn press_scale(press: Option<(Hit, Run)>, hit: Hit) -> f32 {
    press
        .filter(|(h, _)| *h == hit)
        .map_or(1.0, |(_, r)| r.now())
}

/// Apps using the microphone or camera, when the indicator is on.
fn privacy_shown(cfg: &crate::config::Bar) -> Option<crate::privacy::InUse> {
    if !cfg.privacy_dot {
        return None;
    }
    let u = crate::privacy::current();
    u.any().then_some(u)
}

/// The in-use indicator: a camera or microphone (crossed out when muted) with
/// an orange dot.
fn draw_privacy(p: &crate::render::Painter, r: RectF, u: &crate::privacy::InUse, theme: &Theme) {
    let g = if !u.mic.is_empty() {
        if crate::audio::mic_muted() == Some(true) {
            '\u{EC54}'
        } else {
            '\u{E720}'
        }
    } else {
        '\u{E714}'
    };
    p.glyph(g, r, 13.0 * ui_k(), theme.text);
    let orange = crate::render::Rgba::hex(0xF78C1E, 1.0);
    p.fill_circle(r.x + r.w / 2.0 + 7.0, r.y + r.h / 2.0 - 6.0, 3.5, orange);
    if !u.mic.is_empty() && !u.camera.is_empty() {
        p.fill_circle(r.x + r.w / 2.0 + 7.0, r.y + r.h / 2.0 + 6.0, 3.5, orange);
    }
}

/// Font size of the performance widget.
const PERF_SIZE: f32 = 11.5;

/// The widget's text, if it is on.
fn perf_shown(cfg: &crate::config::Bar) -> Option<String> {
    cfg.perf_widget
        .then(|| crate::perf::label(&crate::perf::latest()))
}

/// Draws the performance widget text in `r`.
fn draw_perf(p: &crate::render::Painter, r: RectF, text: &str, theme: &Theme) {
    p.text(text, r, PERF_SIZE, 400, true, theme.text_dim);
}

const PLAYER_W: f32 = 200.0;

/// The room for a battery's symbol, and that at each end of its button.
const BATTERY_ICON: f32 = 18.0;
const BATTERY_PAD: f32 = 5.0;

/// How wide a battery's button is with its text `text` wide.
fn battery_width(text: f32) -> f32 {
    (BATTERY_PAD + BATTERY_ICON * ui_k() + 3.0 + text + BATTERY_PAD).ceil()
}

/// Draws a battery in `r`: its symbol, then its level.
fn draw_battery(p: &crate::render::Painter, r: RectF, b: &Battery, theme: &Theme) {
    let icon = RectF::new(r.x + BATTERY_PAD, r.y, BATTERY_ICON * ui_k(), r.h);
    p.glyph(b.glyph(), icon, 14.0 * ui_k(), b.color(theme, theme.text));
    let x = icon.x + icon.w + 3.0;
    let text = RectF::new(x, r.y, r.x + r.w - x, r.h);
    let c = b.color(theme, theme.text_dim);
    p.text(&battery_text(b), text, PERF_SIZE, 400, false, c);
}

fn battery_text(b: &Battery) -> String {
    format!("{}%", b.percent)
}

/// The compact player, if it is on and there is media: what it shows, and how
/// many other apps have some.
fn player_shown(cfg: &crate::config::Bar) -> Option<(crate::media::NowPlaying, usize)> {
    cfg.media_player.then(crate::media::first).flatten()
}

/// Where the compact player's parts are.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlayerRects {
    id: u64,
    info: RectF,
    play: RectF,
    more: Option<RectF>,
}

/// Draws the compact player in `r`.
fn draw_player(
    p: &crate::render::Painter,
    r: RectF,
    (np, others): &(crate::media::NowPlaying, usize),
    theme: &Theme,
) -> PlayerRects {
    let more_w = if *others > 0 { 28.0 } else { 0.0 };
    let more = (*others > 0).then(|| RectF::new(r.x + r.w - more_w, r.y, more_w, r.h));
    let btn = RectF::new(r.x + r.w - more_w - r.h, r.y, r.h, r.h);
    let info = RectF::new(r.x, r.y, btn.x - r.x, r.h);
    if let Some(m) = more {
        p.text(&format!("+{others}"), m, 11.5, 600, true, theme.text_dim);
    }
    let a = (r.h - 8.0).max(12.0);
    let art = RectF::new(r.x + 4.0, r.y + (r.h - a) / 2.0, a, a);
    match crate::media::art(np.art_version) {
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
    p.glyph(crate::media::play_glyph(np.playing), btn, 12.0, theme.text);
    PlayerRects {
        id: np.id,
        info,
        play: btn,
        more,
    }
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

#[derive(Default, Clone, PartialEq)]
struct Layout {
    beckon: RectF,
    clock: RectF,
    tasks: Vec<(RectF, isize)>,
    tray: Vec<(RectF, u64)>,
    overflow: Option<RectF>,
    bell: RectF,
    volume: Option<RectF>,
    task_more: Option<RectF>,
    pins: Vec<(RectF, usize)>,
    desktops: Option<RectF>,
    player: Option<PlayerRects>,
    perf: Option<RectF>,
    privacy: Option<RectF>,
    batteries: Vec<RectF>,
    /// The settings window's button, and its window.
    settings: Option<(RectF, isize)>,
    /// Windows behind the TaskMore button.
    task_hidden: Vec<isize>,
    /// Each task button's windows (most recent first), by its window handle.
    members: Vec<(isize, Vec<isize>)>,
    /// The running windows of each bar pin, by pin index.
    pin_windows: Vec<Vec<isize>>,
}

/// What a bar shows, gathered once per real change and reused by repaints
/// that only change hover or press state (gathering it means copying the
/// window list, grouping windows by app and copying pins and tray icons).
#[derive(Clone)]
struct Model {
    /// How many virtual desktops there are and which is shown, if the bar
    /// has their button.
    desk: Option<(usize, usize)>,
    cfg: config::Bar,
    theme: Theme,
    tasks: Vec<crate::winlist::WindowInfo>,
    members: Vec<(isize, Vec<isize>)>,
    pin_windows: Vec<Vec<isize>>,
    /// Beckon's settings window, if it is open: not one of the tasks.
    settings: Option<crate::winlist::WindowInfo>,
    tray_shown: Vec<crate::tray::TrayIcon>,
    tray_hidden: Vec<crate::tray::TrayIcon>,
    pins: Vec<crate::pins::Pin>,
    batteries: Vec<Battery>,
}

struct Bar {
    hwnd: HWND,
    /// What the bar shows; None after a change, rebuilt on the next paint.
    model: Option<std::rc::Rc<Model>>,
    /// Pressed button, dragging and open folder as last shown (to tell the
    /// compositor which buttons changed).
    painted: (Option<Hit>, bool, Option<usize>),
    /// The next light paint changes more than the pressed button.
    all_changed: bool,
    /// Performance text this bar last painted (repaint only when it changes).
    perf_text: String,
    monitor: Monitor,
    mode: BarMode,
    edge: Edge,
    rect: RECT,
    surface: Option<Surface>,
    layout: Layout,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    /// The button giving way under the pointer, or springing back: its scale.
    press: Option<(Hit, Run)>,
    tracking: bool,
    /// A bar that is always up, hidden while its monitor shows a full-screen app.
    away: bool,
    /// Why it last came up or went away, for a problem report.
    because: &'static str,
    /// The bar just went out of a full-screen app's way: its tip and preview go too.
    gave_way: bool,
    /// Shown over a fullscreen app for a menu; hidden again once the menu closes.
    forced: bool,
    time: String,
    date: String,
    /// Centered bar: the bar's width in DIPs.
    cur_w: f32,
    /// The window is as wide as this centered bar may get, and clipped to what
    /// the bar fills (`clip`). A window that moves and what is drawn on it
    /// reach the screen a frame apart now and then, so it stays put while the
    /// bar grows and shrinks. Not with blur, which shows on the whole window.
    roomy: bool,
    /// The part of the window that is there: left and right edge, and height.
    clip: Cell<Option<(i32, i32, i32)>>,
    /// Where things on the bar were last drawn, so they glide to new places.
    glide: Glide,
    /// Something is still gliding: the next frame draws it further on.
    gliding: bool,
    /// The window goes to its new place together with the next frame.
    move_pending: bool,
    /// The window is cut to `full_rect` then.
    clip_pending: bool,
    /// Auto-hide: 1.0 fully shown, 0.0 slid away; where the bar is when it
    /// doesn't move.
    shown: f32,
    /// Where it should be, and the slide taking it there.
    show_target: f32,
    slide: Option<Run>,
    /// Typing slid the bar away: it waits for the pointer to move.
    typed_away: bool,
    /// Last time the pointer was on the bar (or it was asked to come up).
    last_inside: std::time::Instant,
    /// Not hidden before this, because something held it open (`holding`).
    held_until: std::time::Instant,
    /// Another monitor touches this bar's edge (see `SHARED_EDGE_PX`).
    shared_edge: bool,
    /// Shared edge: since when the pointer has rested near it.
    edge_since: Option<std::time::Instant>,
    /// Where the bar itself sits when fully shown, in pixels. What is drawn
    /// (`rect`) can be wider, and the window taller too (`reach`).
    full_rect: RECT,
    /// How far the window goes on past the bar, to its screen edge, in pixels:
    /// a click at the very edge is a click on the bar (see `edge_reach`).
    reach: i32,
    placed: bool,
    animating: bool,
    /// Whether the window is currently shown (auto-hide hides it when slid away).
    visible: bool,
    /// A pin or task button being pressed or dragged.
    drag: Option<Drag>,
    /// A paint was skipped while the window was hidden; paint when it shows.
    stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DragItem {
    Pin(usize),
    Task(isize),
    /// A tray icon, by tray id: from this bar, or from the ^ flyout.
    Tray(u64),
}

/// Where a drag would drop if released now.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DropAt {
    /// Into the pins, before this index.
    Pins(usize),
    /// Into the window buttons, before this index.
    Tasks(usize),
    /// Onto a group or folder pin.
    Group(usize),
    /// Onto a plain pin: both become a new group there.
    Merge(usize),
    /// Off the bar: unpin.
    Unpin,
    /// Onto another monitor's bar: move the windows there.
    Monitor(isize),
    /// Into the tray icons, before this index (keep the icon on the bar).
    Tray(usize),
    /// Onto the ^ button, into the open flyout or off the bar: hide the icon.
    HideTray,
    Nowhere,
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    item: DragItem,
    start: (f32, f32),
    /// Moved far enough to count as a drag rather than a click.
    active: bool,
    at: DropAt,
    /// Where to draw the insertion line, in DIPs.
    line_x: Option<f32>,
}

const DRAG_START: f32 = 6.0;

thread_local! {
    /// Window buttons in the order the user dragged them into (handles).
    static TASK_ORDER: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

/// Sorts window buttons by the dragged order; others keep their place after them.
fn apply_task_order(tasks: &mut [crate::winlist::WindowInfo]) {
    TASK_ORDER.with(|o| {
        let o = o.borrow();
        if o.is_empty() {
            return;
        }
        tasks.sort_by_key(|t| {
            o.iter()
                .position(|h| *h == t.hwnd.0 as isize)
                .unwrap_or(usize::MAX)
        });
    });
}

/// Moves the windows of the button at `from` in front of those of the button
/// at `slot`, or to the end if there is none. `buttons` are one bar's buttons,
/// each with its windows; `order` has the windows of every bar.
fn move_button(order: &mut Vec<isize>, buttons: &[Vec<isize>], from: usize, slot: usize) {
    let moving = &buttons[from];
    // Dropped on its own left half, `slot` is the button itself: it then goes
    // in front of the next one, where it was.
    let mut next = (slot..buttons.len()).filter(|i| *i != from);
    let (moved, mut rest): (Vec<isize>, Vec<isize>) =
        order.iter().partition(|h| moving.contains(h));
    let at = next
        .find_map(|i| rest.iter().position(|h| buttons[i].contains(h)))
        .unwrap_or(rest.len());
    rest.splice(at..at, moved);
    *order = rest;
}

/// Draws the insertion line or the group highlight for a drag in progress.
fn draw_drag(
    p: &crate::render::Painter,
    drag: Option<Drag>,
    pins: &[(RectF, usize)],
    h: f32,
    theme: &Theme,
) {
    let Some(d) = drag.filter(|d| d.active) else {
        return;
    };
    if let Some(x) = d.line_x {
        p.fill_round_rect(RectF::new(x - 1.5, 4.0, 3.0, h - 8.0), 1.5, theme.accent);
    }
    if let DropAt::Group(g) = d.at {
        if let Some((r, _)) = pins.iter().find(|(_, i)| *i == g) {
            p.stroke_round_rect(*r, 6.0, theme.accent, 2.0);
        }
    }
}

struct Shared {
    cfg: config::Bar,
    main: HWND,
    theme: Theme,
    /// Shortcuts, folders and groups pinned to the bar (pins.toml).
    pins: Vec<crate::pins::Pin>,
}

/// Re-reads the bar's pins from pins.toml and repaints. A file with a typo
/// changes nothing (false): the bar keeps the pins it shows.
pub fn reload_pins() -> bool {
    let Some(pins) = crate::pins::Pins::try_load().map(|p| p.bar) else {
        return false;
    };
    SHARED.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            if let Some(s) = s.as_mut() {
                s.pins = pins;
            }
        }
    });
    repaint_all();
    true
}

/// The windows of the task button standing for `rep`.
fn group_of(members: &[(isize, Vec<isize>)], rep: HWND) -> &[isize] {
    members
        .iter()
        .find(|(h, _)| *h == rep.0 as isize)
        .map(|(_, m)| m.as_slice())
        .unwrap_or(&[])
}

/// Whether the window in front is one of `windows` (and not minimized).
fn group_active(windows: &[isize], active: Option<HWND>) -> bool {
    active.is_some_and(|a| windows.contains(&(a.0 as isize)) && !unsafe { IsIconic(a).as_bool() })
}

/// The running indicator on the screen-edge side of an entry with `n` windows:
/// a short line for one window, a dot per window for 2 to 4, and four dots and a
/// dash for more. Accent-colored and wider when the app is in front. Symbols
/// rather than a number, so the count can't be mistaken for unread messages.
#[allow(clippy::too_many_arguments)]
fn draw_running(
    p: &crate::render::Painter,
    r: RectF,
    py: f32,
    n: usize,
    active: bool,
    active_w: f32,
    idle_w: f32,
    theme: &Theme,
) {
    let color = if active { theme.accent } else { theme.text_dim };
    if n == 0 {
        return;
    }
    if n == 1 {
        let pw = if active { active_w } else { idle_w };
        p.fill_round_rect(RectF::new(r.x + (r.w - pw) / 2.0, py, pw, 3.0), 1.5, color);
        return;
    }
    let (dot, gap, dash) = (3.0f32, 2.5f32, 6.0f32);
    let dots = n.min(4);
    let extra = if n > 4 { gap + dash } else { 0.0 };
    let total = dots as f32 * dot + (dots - 1) as f32 * gap + extra;
    let mut x = r.x + (r.w - total) / 2.0;
    for _ in 0..dots {
        p.fill_round_rect(RectF::new(x, py, dot, dot), dot / 2.0, color);
        x += dot + gap;
    }
    if n > 4 {
        p.fill_round_rect(RectF::new(x, py, dash, dot), dot / 2.0, color);
    }
}

/// The button of Beckon's settings window: its gear, and the same line below
/// as under a window button.
fn draw_settings(
    p: &crate::render::Painter,
    r: RectF,
    w: &crate::winlist::WindowInfo,
    press: f32,
    edge_bottom: bool,
    active_w: f32,
    theme: &Theme,
) {
    let active = crate::winlist::active() == Some(w.hwnd);
    if active {
        p.fill_round_rect(r, 6.0, theme.hover);
    }
    let color = theme.accent.fade(if w.minimized { 0.6 } else { 1.0 });
    let size = crate::render::bar_icon();
    p.scaled(r, press, || p.glyph(crate::gear::GLYPH, r, size, color));
    let py = if edge_bottom {
        r.y + r.h - 2.5
    } else {
        r.y - 0.5
    };
    draw_running(p, r, py, 1, active, active_w, active_w * 0.35, theme);
}

/// Running state of a pinned app: the indicator line under it (accent when in
/// front) and the window count.
fn draw_pin_running(
    p: &crate::render::Painter,
    r: RectF,
    windows: &[isize],
    active: Option<HWND>,
    edge_bottom: bool,
    active_w: f32,
    theme: &Theme,
) {
    if windows.is_empty() {
        return;
    }
    let icon = crate::render::bar_icon();
    let ir = RectF::new(
        r.x + (r.w - icon) / 2.0,
        r.y + (r.h - icon) / 2.0,
        icon,
        icon,
    );
    crate::badges::draw(p, ir, windows, theme.bar_bg);
    let py = if edge_bottom {
        r.y + r.h - 2.5
    } else {
        r.y - 0.5
    };
    draw_running(
        p,
        r,
        py,
        windows.len(),
        group_active(windows, active),
        active_w,
        active_w * 0.35,
        theme,
    );
}

/// How much bigger than the 16 px default the bar's icons are (1 to 2),
/// for glyphs and text that should grow with them.
fn ui_k() -> f32 {
    (crate::render::bar_icon() / 16.0).clamp(1.0, 2.0)
}

/// Tray icons are drawn smaller than app icons (at least 4 DIPs, 14 to 20)
/// so the two read as different kinds of things.
fn tray_icon() -> f32 {
    (crate::render::bar_icon() - 4.0).clamp(14.0, 20.0)
}

/// Width of one tray icon's slot: the icon plus a little room, so tray icons
/// sit closer together than app buttons.
fn tray_slot() -> f32 {
    tray_icon() + 8.0
}

/// Draws a bar pin's icon in `r`.
/// A window button's icon with its badges, in `ir`.
fn draw_task_icon(
    p: &crate::render::Painter,
    t: &crate::winlist::WindowInfo,
    ir: RectF,
    group: &[isize],
    theme: &Theme,
) {
    let opacity = if t.minimized { 0.6 } else { 1.0 };
    match crate::icons::for_window(t.hwnd, p.px(ir.w)) {
        Some(b) => p.bitmap(&b, ir, opacity),
        None => p.fill_round_rect(ir, 4.0, theme.text_dim.with_alpha(0.4)),
    }
    draw_mute_badge(p, ir, t.hwnd, theme);
    crate::badges::draw(p, ir, group, theme.bar_bg);
}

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
        crate::icons::for_target(&pin.target, true, p.px(ir.w))
    };
    match bmp {
        Some(b) => p.bitmap(&b, ir, 1.0),
        None if pin.group => p.glyph('\u{E8B7}', r, 15.0 * ui_k(), theme.accent),
        None => p.glyph('\u{E8A5}', r, 14.0 * ui_k(), theme.text),
    }
}

thread_local! {
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
    static CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    /// The mixer lists every output device (config `[mixer] all_devices`).
    static MIXER_ALL: Cell<bool> = const { Cell::new(true) };
    /// The volume icon's last drawn state, to repaint when it changes elsewhere.
    static VOLUME_SEEN: Cell<Option<(u32, bool)>> = const { Cell::new(None) };
    /// A point whose monitor's bar should come up once the bar list is free.
    static PENDING_REVEAL: Cell<Option<POINT>> = const { Cell::new(None) };
    /// Where the mouse hook just saw the pointer touch a sleeping bar's edge.
    static AT_EDGE: Cell<Option<(POINT, std::time::Instant)>> = const { Cell::new(None) };
    /// When a typing key was last pressed.
    static LAST_TYPED: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    /// Win+T: the window button picked so far, and the bar it is on.
    static STEP: Cell<Option<(isize, isize)>> = const { Cell::new(None) };
    /// Apps opened from a pin that have no new window yet, and whether one of
    /// them just stopped being that.
    static STARTING: RefCell<Vec<Starting>> = const { RefCell::new(Vec::new()) };
    static START_ENDED: Cell<bool> = const { Cell::new(false) };
    /// The thread timer of a deferred `repaint_all`, 0 when none is pending.
    static REPAINT_TIMER: Cell<usize> = const { Cell::new(0) };
}

// The mouse hook reads these two on its own thread. It never waits for them,
// so they are only locked for a moment.

/// Bars with nothing to watch: they check once a second instead of ten times,
/// until what the entry says wakes them.
static SLEEPING: Mutex<Vec<(isize, Wake)>> = Mutex::new(Vec::new());
/// Where the pointer rested when typing hid a bar, until it moves.
static TYPED_AT: Mutex<Option<POINT>> = Mutex::new(None);

fn sleeping() -> MutexGuard<'static, Vec<(isize, Wake)>> {
    SLEEPING.lock().unwrap_or_else(|e| e.into_inner())
}

fn typed_at() -> MutexGuard<'static, Option<POINT>> {
    TYPED_AT.lock().unwrap_or_else(|e| e.into_inner())
}

/// A bar that shows without being asked for (it doesn't auto-hide, or smart
/// hide sees nothing under it) comes back once typing has paused this long.
const TYPING_PAUSE_MS: u128 = 1000;

const POLL_FAST_MS: u32 = 100;
/// An auto-hide edge shared with another monitor: the pointer can't stop at
/// it, so the bar comes up when the pointer rests this close to the edge...
const SHARED_EDGE_PX: i32 = 3;
/// ...for this long. Crossing to the other monitor doesn't rest there.
const SHARED_EDGE_REST_MS: u128 = 300;
const POLL_SLOW_MS: u32 = 1000;
/// The check while something holds a shown bar open.
const POLL_HELD_MS: u32 = 250;
/// How much longer a bar stays after a menu or panel held it open, if its hide
/// delay is over by then: another may open right after the one that closed.
const HELD_MORE_MS: u32 = 100;

/// Puts the sleeping bars that `which` picks back on the fast check.
fn wake(which: impl Fn(isize, &Wake) -> bool) {
    let mut woken = Vec::new();
    sleeping().retain(|(h, w)| {
        let wakes = which(*h, w);
        if wakes {
            woken.push(*h);
        }
        !wakes
    });
    for h in woken {
        unsafe {
            SetTimer(Some(HWND(h as *mut _)), TIMER_POLL, POLL_FAST_MS, None);
        }
    }
}

/// Wakes every sleeping bar (a reveal is pending for one of them).
fn wake_all() {
    wake(|_, _| true);
}

/// What wakes a bar whose check has slowed down to once a second.
#[derive(Clone, Copy)]
enum Wake {
    /// Hidden auto-hide bar: the pointer touches its screen edge.
    AtEdge { m: RECT, bottom: bool, shared: bool },
    /// Shown auto-hide bar with the pointer on it: the pointer leaves the
    /// area that keeps it up (then the hide delay starts).
    Leaves {
        r: RECT,
        m: RECT,
        bottom: bool,
        shared: bool,
    },
    /// Bar that is always up: the focus changes (a game may have taken it).
    Focus,
}

/// Why the mouse hook woke a bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Woken {
    /// The pointer moved after typing had hidden a bar.
    Moved = 0,
    /// The pointer left the bar.
    Left = 1,
    /// The pointer touches the bar's screen edge.
    AtEdge = 2,
}

impl Wake {
    /// Whether a pointer at `pt` wakes the bar.
    fn by_pointer(self, pt: POINT) -> Option<Woken> {
        let on_edge = |m, bottom, shared| {
            if shared {
                pt
            } else {
                pushed_back(m, bottom, pt)
            }
        };
        match self {
            Wake::AtEdge { m, bottom, shared } => {
                let px = if shared { SHARED_EDGE_PX } else { 2 };
                in_edge_strip(m, bottom, px, on_edge(m, bottom, shared)).then_some(Woken::AtEdge)
            }
            Wake::Leaves {
                r,
                m,
                bottom,
                shared,
            } => (!keeps_up(r, m, bottom, on_edge(m, bottom, shared))).then_some(Woken::Left),
            Wake::Focus => None,
        }
    }
}

fn ms(n: u32) -> std::time::Duration {
    std::time::Duration::from_millis(n as u64)
}

/// How long a bar still stays: the hide delay runs from when the pointer left,
/// also while a menu or a preview holds the bar open.
fn stays_for(
    last_inside: std::time::Instant,
    delay_ms: u32,
    held_until: std::time::Instant,
    now: std::time::Instant,
) -> std::time::Duration {
    (last_inside + ms(delay_ms))
        .max(held_until)
        .saturating_duration_since(now)
}

/// Whether a pointer at `pt` keeps a shown auto-hide bar up: on the bar, in
/// the strip between it and the screen edge, or anywhere on that edge.
fn keeps_up(r: RECT, m: RECT, bottom: bool, pt: POINT) -> bool {
    let (top, bot) = if bottom {
        (r.top - 2, m.bottom)
    } else {
        (m.top, r.bottom + 2)
    };
    let inside = pt.x >= r.left - 2 && pt.x < r.right + 2 && pt.y >= top && pt.y < bot;
    let at_edge = pt.x >= m.left
        && pt.x < m.right
        && if bottom {
            pt.y >= m.bottom - 1 && pt.y < m.bottom
        } else {
            pt.y == m.top
        };
    inside || at_edge
}

/// Whether `pt` is within `px` pixels of the bar's screen edge.
fn in_edge_strip(m: RECT, bottom: bool, px: i32, pt: POINT) -> bool {
    pt.x >= m.left
        && pt.x < m.right
        && if bottom {
            pt.y >= m.bottom - px && pt.y < m.bottom
        } else {
            pt.y >= m.top && pt.y < m.top + px
        }
}

/// The most of its monitor's width a centered bar may take, in percent.
fn max_width_pct(cfg: &config::Bar) -> i32 {
    cfg.centered_max_width_pct.clamp(20, 100) as i32
}

/// The left and right edge of something `part` wide in the middle of `whole`.
fn middle(whole: i32, part: i32) -> (i32, i32) {
    let left = (whole - part).max(0) / 2;
    (left, left + part)
}

/// The space around the buttons on a bar, in DIPs.
const PAD: f32 = 4.0;

/// How much of the `gap` pixels between a bar and its screen edge the bar's
/// window covers. All of it when it is the usual small gap, which the pointer
/// lands in when it touches the edge to bring the bar up. A bar set far from
/// the edge leaves the space to the window behind.
fn edge_reach(gap: i32, scale: f32) -> i32 {
    if (0..=(24.0 * scale) as i32).contains(&gap) {
        gap
    } else {
        0
    }
}

/// `x`, moved off the bar's ends (`left` to `right`) onto the first or last
/// button when it is in the space beside them.
fn off_the_ends(x: f32, left: f32, right: f32) -> f32 {
    if x < left || x >= right || right - left <= 2.0 * PAD {
        return x;
    }
    x.clamp(left + PAD, right - PAD - 0.1)
}

/// How wide the window of a centered bar is that needs `need` pixels now and
/// may grow to `most`, in a space of `space`. It leaves an even number of
/// pixels over, so the bar is in the same place as on a window its own size.
fn roomy_width(space: i32, most: i32, need: i32) -> i32 {
    let w = most.min(space).max(need);
    w + (space - w).rem_euclid(2)
}

/// Whether another monitor touches this monitor's bottom (or top) edge, so
/// the pointer passes over that edge instead of stopping at it.
fn edge_shared(m: RECT, bottom: bool) -> bool {
    crate::monitors::all().iter().any(|o| {
        let r = o.rect;
        let touches = if bottom {
            r.top == m.bottom
        } else {
            r.bottom == m.top
        };
        touches && r.left < m.right && r.right > m.left
    })
}

/// Whether two points are apart by more than a nudge of the desk.
fn moved(from: POINT, to: POINT) -> bool {
    (from.x - to.x).abs() > 3 || (from.y - to.y).abs() > 3
}

/// True while the pointer still rests where it was when typing hid a bar.
fn rests_since_typing(pt: POINT) -> bool {
    let mut at = typed_at();
    at.take_if(|at| moved(*at, pt));
    at.is_some()
}

/// Whether a typing key was pressed within the last moment.
fn typing_now() -> bool {
    LAST_TYPED
        .with(|c| c.get())
        .is_some_and(|t| t.elapsed().as_millis() < TYPING_PAUSE_MS)
}

fn typing_may_hide() -> bool {
    BARS.with(|b| {
        b.try_borrow()
            .is_ok_and(|v| v.iter().any(Bar::hides_for_typing))
    })
}

/// A typing key was pressed. If it went to another app, the bar on that app's
/// monitor slides away, unless something opened from a bar holds it.
pub fn typed() {
    LAST_TYPED.with(|c| c.set(Some(std::time::Instant::now())));
    if !typing_may_hide() {
        return;
    }
    let monitor = unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() || crate::gamemode::is_ours(fg) || crate::gamemode::is_desktop(fg) {
            return;
        }
        MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
    };
    if held_by_panel(monitor) {
        return;
    }
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let hidden = BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let bar = bars
            .iter_mut()
            .find(|x| x.monitor.handle == monitor && x.hides_for_typing())?;
        bar.typed_away = true;
        bar.slide_out();
        bar.note("typing in another app");
        Some(bar.hwnd)
    });
    let Some(hwnd) = hidden else {
        return;
    };
    *typed_at() = Some(pt);
    gone_from_pointer(hwnd);
}

/// The bar went away without the pointer leaving it: what the pointer had
/// opened or lit up on it goes too.
fn gone_from_pointer(hwnd: HWND) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    if with_bar(hwnd, |b| b.on_monitor(pt)) == Some(true) {
        // The tip and preview belong to the bar under the pointer.
        crate::trayui::hide_tip();
        crate::preview::hide();
    }
    paint_light(hwnd);
}

/// From the mouse hook, on its thread: the pointer moved. Wakes a sleeping bar
/// whose screen edge the pointer touches, so edge reveal stays instant, and a
/// shown bar the pointer just left, so its hide delay starts now.
pub fn pointer_moved(pt: POINT) {
    // Busy: the next move, or the bar's slow check, does it.
    let (Ok(mut bars), Ok(mut typed)) = (SLEEPING.try_lock(), TYPED_AT.try_lock()) else {
        return;
    };
    // A bar hidden by typing may come back now.
    let typing_over = typed.take_if(|at| moved(*at, pt)).is_some();
    bars.retain(|&(h, w)| {
        let why = w
            .by_pointer(pt)
            .or_else(|| typing_over.then_some(Woken::Moved));
        if let Some(why) = why {
            let at = crate::app::pack_point(pt);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(h as *mut _)),
                    WM_BAR_WAKE,
                    WPARAM(why as usize),
                    at,
                );
            }
        }
        why.is_none()
    });
}

/// The mouse hook woke this bar.
fn woken(hwnd: HWND, why: usize, at: POINT) {
    // It may have gone back to sleep since the hook looked.
    sleeping().retain(|(h, _)| *h != hwnd.0 as isize);
    unsafe {
        SetTimer(Some(hwnd), TIMER_POLL, POLL_FAST_MS, None);
    }
    let now = std::time::Instant::now();
    if why == Woken::Left as usize {
        // It was on the bar until this move.
        with_bar(hwnd, |b| b.last_inside = now);
    } else if why == Woken::AtEdge as usize {
        // The bar comes up now, not when its check is due. Windows may move
        // the pointer only after the hook, so the check gets the place.
        AT_EDGE.with(|c| c.set(Some((at, now))));
        check(hwnd);
    }
}

/// One check of a bar: whether it comes up or goes away, and when to look next.
fn check(hwnd: HWND) {
    let _probe = crate::stats::probe("bar poll");
    let polled = shared(|s| {
        let changed = with_bar(hwnd, |b| {
            let changed = b.poll(&s.cfg);
            b.pace_poll(&s.cfg);
            (changed, std::mem::take(&mut b.gave_way))
        });
        (changed, s.cfg.volume_icon)
    });
    if let Some((polled, volume_icon)) = polled {
        let changed = polled.map(|(changed, _)| changed);
        if polled.is_some_and(|(_, gave_way)| gave_way) {
            gone_from_pointer(hwnd);
        }
        // A bar that starts to move repaints by itself if it has to.
        if changed != Some(true)
            && ((!crate::audiowatch::live()
                && ((volume_icon && volume_changed()) || crate::audio::muted_changed()))
                || crate::privacy::take_changed())
        {
            repaint_all();
        }
    }
}

/// `pt` on the monitor if it lies past the bar's screen edge: the hook reports
/// where the mouse was pushed to, which can be beyond the edge the pointer
/// stops at.
fn pushed_back(m: RECT, bottom: bool, mut pt: POINT) -> POINT {
    if bottom {
        pt.y = pt.y.min(m.bottom - 1);
    } else {
        pt.y = pt.y.max(m.top);
    }
    pt
}

/// The focus moved to another window, or its app went full screen: shown bars
/// check for full-screen apps now. If the focus moved to an admin window, no
/// bar can sleep: Windows hides the pointer from the hook that would wake it.
pub fn focus_changed() {
    let blind = util::admin_in_front();
    wake(|_, w| blind || matches!(w, Wake::Focus | Wake::Leaves { .. }));
}

/// Brings up the bar on the monitor that contains `pt` (screen pixels), even
/// over a fullscreen app; it stays up while a Beckon menu is open.
pub fn reveal_at(pt: POINT) {
    let hwnd = BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let bar = bars.iter_mut().find(|x| x.on_monitor(pt));
        Some(bar.map(|bar| {
            bar.force_reveal();
            bar.hwnd
        }))
    });
    match hwnd {
        Some(Some(h)) => paint(h),
        // No bar on this monitor: nothing to bring up, now or later.
        Some(None) => {}
        None => reveal_later(pt),
    }
}

/// The bar list is busy: the bars bring themselves up at their next check.
fn reveal_later(pt: POINT) {
    PENDING_REVEAL.with(|c| c.set(Some(pt)));
    wake_all();
}

pub fn set_mixer_all_devices(all: bool) {
    MIXER_ALL.with(|c| c.set(all));
}

/// Opens the volume mixer for a hotkey or menu: from the volume icon on the
/// bar of `pt`'s monitor if there is one, else at `pt`.
pub fn open_mixer(pt: POINT) {
    let all = MIXER_ALL.with(|c| c.get());
    let from_bar = BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let bar = bars.iter_mut().find(|x| x.on_monitor(pt))?;
        bar.layout.volume?;
        bar.force_reveal();
        Some((
            bar.anchor_for(Hit::Volume),
            bar.edge == Edge::Bottom,
            bar.hwnd,
        ))
    });
    let Some(theme) = shared(|s| s.theme) else {
        return;
    };
    match from_bar {
        Some((anchor, above, hwnd)) => {
            paint(hwnd);
            crate::mixer::toggle(anchor, above, theme, all);
        }
        None => {
            let mid = unsafe {
                let m = windows::Win32::Graphics::Gdi::MonitorFromPoint(
                    pt,
                    windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                );
                let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
                    cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>()
                        as u32,
                    ..Default::default()
                };
                let _ = windows::Win32::Graphics::Gdi::GetMonitorInfoW(m, &mut mi);
                (mi.rcMonitor.top + mi.rcMonitor.bottom) / 2
            };
            crate::mixer::toggle(pt, pt.y > mid, theme, all);
        }
    }
}

/// The volume icon: a speaker glyph for the default output's level.
fn draw_volume(p: &crate::render::Painter, r: RectF, theme: &Theme) {
    let state = crate::audio::master();
    VOLUME_SEEN.with(|c| c.set(state));
    let g = match state {
        Some((v, m)) => crate::audio::glyph(v, m),
        None => '\u{E74F}',
    };
    p.glyph(g, r, 14.0 * ui_k(), theme.text);
}

/// Repaints bars when the volume was changed elsewhere (keyboard keys, apps).
/// A small crossed speaker on a window button whose app is muted.
fn draw_mute_badge(p: &crate::render::Painter, ir: RectF, hwnd: HWND, theme: &Theme) {
    let Some(key) = crate::audio::key_of_window(hwnd) else {
        return;
    };
    if !crate::audio::app_muted(&key) {
        return;
    }
    let d = (ir.w * 0.6).max(11.0);
    let br = RectF::new(ir.x + ir.w - d * 0.6, ir.y + ir.h - d * 0.6, d, d);
    p.fill_circle(
        br.x + d / 2.0,
        br.y + d / 2.0,
        d / 2.0,
        theme.bar_bg.with_alpha(1.0),
    );
    p.glyph('\u{E74F}', br, d * 0.62, theme.text);
}

/// Alt+wheel or Alt+middle-click on a window button: changes or mutes its
/// app's volume and shows the level in a tip.
fn app_volume(hwnd: HWND, h: isize, delta: Option<i32>) {
    // A bare Alt tap would put the focused app into menu mode on release:
    // an unassigned key press in between makes it a chord instead.
    crate::winkey::send_mask();
    let win = util::isize_to_hwnd(h);
    let Some(key) = crate::audio::key_of_window(win) else {
        return;
    };
    let level = match delta {
        Some(d) => crate::audio::nudge_app(&key, d),
        None => crate::audio::toggle_app_mute(&key),
    };
    let tip = match level {
        Some(l) if l.muted => format!("{}: muted", l.name),
        Some(l) => format!("{}: volume {}%", l.name, l.volume),
        None => "This app hasn't played sound yet".to_string(),
    };
    repaint_all();
    if let (Some(theme), Some(anchor)) = (
        shared(|s| s.theme),
        with_bar(hwnd, |b| {
            (b.anchor_for(Hit::Task(h)), b.edge == Edge::Bottom)
        }),
    ) {
        crate::trayui::show_tip(&tip, anchor.0, anchor.1, theme);
    }
}

fn alt_down() -> bool {
    unsafe {
        windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(
            windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU.0 as i32,
        ) < 0
    }
}

/// Something audio changed (volume, mute, devices, apps' sessions): repaint
/// if the volume icon or an app's mute mark now looks different.
pub fn on_audio_changed() {
    let vol = shared(|s| s.cfg.volume_icon).unwrap_or(false) && volume_changed();
    let muted = crate::audio::muted_changed();
    if vol || muted {
        repaint_all();
    }
}

fn volume_changed() -> bool {
    let seen = VOLUME_SEEN.with(|c| c.get());
    seen.is_some() && crate::audio::master() != seen
}

/// Lets auto-hiding bars slide away right now instead of after the hide delay
/// (everything that held them up was just closed with the Win key).
pub fn retract_all() {
    let long_ago = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(3600))
        .unwrap_or_else(std::time::Instant::now);
    BARS.with(|b| {
        if let Ok(mut v) = b.try_borrow_mut() {
            for bar in v.iter_mut() {
                bar.last_inside = long_ago;
                bar.held_until = long_ago;
                if bar.show_target > 0.0 {
                    unsafe {
                        SetTimer(Some(bar.hwnd), TIMER_POLL, USER_TIMER_MINIMUM, None);
                    }
                }
            }
        }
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
                        bar.reveal_for("Settings opened").then_some(bar.hwnd)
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

/// The bar's light/dark setting.
pub fn theme_mode() -> config::ThemeMode {
    shared(|s| s.cfg.theme).unwrap_or(config::ThemeMode::System)
}

/// Number of live bars.
pub fn count() -> usize {
    BARS.with(|b| b.try_borrow().map_or(0, |v| v.len()))
}

/// Destroys every bar and releases the screen space they reserved.
pub fn destroy_all() {
    sleeping().clear();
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
    let theme = Theme::current(cfg.theme, crate::theme::wants_blur(cfg.blur));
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
            Ok(mut bar) => {
                let hwnd = bar.hwnd;
                // Games change the resolution, which rebuilds the bars: not a
                // moment over the game.
                bar.start_hidden(cfg);
                let visible = bar.visible && !bar.away;
                BARS.with(|b| b.borrow_mut().push(bar));
                paint_now(hwnd);
                if visible {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
            }
            Err(e) => tracing::error!(monitor = monitor.number, "could not create bar: {e}"),
        }
    }
    tracing::info!(bars = count(), "bars built");
}

/// Every bar's window, or None while the bar list is borrowed (from a nested
/// message loop).
fn bar_windows() -> Option<Vec<HWND>> {
    BARS.with(|b| Some(b.try_borrow().ok()?.iter().map(|x| x.hwnd).collect()))
}

/// Repaints every bar (the window list or active window changed). Called
/// while the bar list is borrowed, it repaints shortly after instead.
pub fn repaint_all() {
    match bar_windows() {
        Some(hwnds) => hwnds.into_iter().for_each(paint),
        None => repaint_soon(),
    }
}

/// Repaints every bar from what it worked out for its last full paint: for
/// animation frames, where nothing but the drawing itself moved.
pub fn repaint_all_light() {
    for h in bar_windows().into_iter().flatten() {
        with_bar(h, |b| b.all_changed = true);
        paint_light(h);
    }
}

/// Window titles changed and nothing else did: repaints only the bars that
/// show titles.
pub fn titles_changed() {
    let labels = shared(|s| s.cfg.task_labels).unwrap_or(true);
    let Some(hwnds) = bar_windows() else {
        return repaint_soon();
    };
    for h in hwnds {
        if labels && with_bar(h, |b| b.mode != BarMode::Centered) == Some(true) {
            paint(h);
        }
    }
}

/// Tray icons changed and nothing else did: the bars keep what they worked
/// out about windows and pins.
pub fn tray_changed() {
    let Some(hwnds) = bar_windows() else {
        return repaint_soon();
    };
    for h in hwnds {
        let shows = with_bar(h, |b| {
            let Some(m) = b.model.as_mut() else {
                return true; // worked out anew by the next paint
            };
            if m.cfg.hide_tray {
                return false;
            }
            let m = std::rc::Rc::make_mut(m);
            (m.tray_shown, m.tray_hidden) = crate::tray::icons();
            b.all_changed = true;
            true
        });
        if shows == Some(true) {
            paint_light(h);
        }
    }
}

/// Whether the bar list is borrowed right now (a bar call is under way
/// further up the stack, and a nested message loop brought us here).
pub fn busy() -> bool {
    BARS.with(|b| b.try_borrow_mut().is_err())
}

/// Repaints every bar once the bar list is free, on a thread timer (a timer
/// rather than a posted message: it fires at most every few ms while a
/// nested loop keeps the list borrowed, instead of spinning).
fn repaint_soon() {
    if REPAINT_TIMER.with(|t| t.get()) != 0 {
        return;
    }
    let id = unsafe { SetTimer(None, 0, 30, Some(repaint_timer)) };
    REPAINT_TIMER.with(|t| t.set(id));
}

unsafe extern "system" fn repaint_timer(_: HWND, _: u32, _: usize, _: u32) {
    if busy() {
        return; // still borrowed: try again on the next tick
    }
    let id = REPAINT_TIMER.with(|t| t.replace(0));
    if id != 0 {
        let _ = unsafe { KillTimer(None, id) };
    }
    repaint_all();
}

/// Today's date in full, the way Windows writes it, always with the weekday.
fn full_date() -> String {
    let st = unsafe { GetLocalTime() };
    let mut buf = [0u16; 128];
    let n = unsafe { GetDateFormatEx(None, DATE_LONGDATE, Some(&st), None, Some(&mut buf), None) };
    let long = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
    let n = unsafe {
        GetDateFormatEx(
            None,
            ENUM_DATE_FORMATS_FLAGS(0),
            Some(&st),
            w!("dddd"),
            Some(&mut buf),
            None,
        )
    };
    let weekday = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
    with_weekday(&long, &weekday)
}

/// Not every country's long date names the day.
fn with_weekday(date: &str, weekday: &str) -> String {
    if date.to_lowercase().contains(&weekday.to_lowercase()) {
        date.to_string()
    } else {
        format!("{weekday}, {date}")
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
    let edge = cfg.edge_for(monitor.number);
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
    let blur = crate::theme::wants_blur(cfg.blur);
    let roomy = mode == BarMode::Centered && !blur;
    // The corners of a window with room to spare aren't the bar's.
    let corner: DWM_WINDOW_CORNER_PREFERENCE = if mode != BarMode::Docked && !roomy {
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
        // No window border either: Windows 11 draws a 1 px outline on rounded
        // windows, which stays put while the bar's content slides (it lagged
        // behind the bar). DWMWA_BORDER_COLOR (34) = DWMWA_COLOR_NONE.
        let none: u32 = 0xFFFF_FFFE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(34),
            &none as *const _ as *const _,
            4,
        );
    }
    apply_dark_mode(hwnd);
    if blur {
        enable_blur(hwnd);
    }
    // Every bar registers as an app bar so it hears about full-screen apps;
    // only docked bars reserve screen space.
    let mut abd = appbar_data(hwnd);
    crate::tray::appbar(ABM_NEW, &mut abd);
    let shared_edge = edge_shared(monitor.rect, edge == Edge::Bottom);
    let mut bar = Bar {
        hwnd,
        perf_text: String::new(),
        monitor,
        mode,
        edge,
        rect: RECT::default(),
        surface: None,
        layout: Layout::default(),
        hover: None,
        pressed: None,
        tracking: false,
        away: false,
        because: "it was just made",
        gave_way: false,
        forced: false,
        time: String::new(),
        date: String::new(),
        cur_w: 300.0,
        roomy,
        clip: Cell::new(None),
        glide: Glide::default(),
        gliding: false,
        move_pending: false,
        clip_pending: false,
        shown: 1.0,
        show_target: 1.0,
        slide: None,
        typed_away: false,
        last_inside: std::time::Instant::now(),
        held_until: std::time::Instant::now(),
        shared_edge,
        edge_since: None,
        full_rect: RECT::default(),
        reach: 0,
        placed: false,
        animating: false,
        drag: None,
        visible: true,
        stale: false,
        model: None,
        press: None,
        painted: (None, false, None),
        all_changed: false,
    };
    bar.position(cfg);
    // Docked bars too: `pace_poll` slows the check down where little changes.
    unsafe {
        SetTimer(Some(hwnd), TIMER_POLL, POLL_FAST_MS, None);
    }
    let (w, h) = (
        bar.rect.right - bar.rect.left,
        bar.rect.bottom - bar.rect.top,
    );
    bar.surface = Some(Surface::new(hwnd, w as u32, h as u32)?);
    bar.rest_offset();
    bar.update_clock();
    // Bars are rebuilt when the setting changes, so the timer only runs
    // while the widget is on.
    if cfg.perf_widget {
        unsafe {
            SetTimer(Some(hwnd), TIMER_PERF, 2000, None);
        }
    }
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
    /// Works out where the dragged item would land at (x, y) in DIPs.
    fn drop_at(&self, item: DragItem, x: f32, y: f32) -> (DropAt, Option<f32>) {
        if matches!(item, DragItem::Tray(_)) {
            let (_, bh) = self.size_dips();
            let s = self.scale();
            let screen = POINT {
                x: self.rect.left + (x * s) as i32,
                y: self.rect.top + (y * s) as i32,
            };
            let on_flyout = crate::trayui::flyout_rect().is_some_and(|r| {
                screen.x >= r.left && screen.x < r.right && screen.y >= r.top && screen.y < r.bottom
            });
            let on_chevron = self.layout.overflow.is_some_and(|r| {
                x >= r.x - 4.0 && x <= r.x + r.w + 4.0 && y >= -8.0 && y <= bh + 8.0
            });
            if on_flyout || on_chevron || y < -30.0 || y > bh + 30.0 {
                return (DropAt::HideTray, None);
            }
            return self.tray_slot_at(x);
        }
        if let Some(m) = self.other_bar_monitor(x, y) {
            return (DropAt::Monitor(m), None);
        }
        let (_, bh) = self.size_dips();
        let off_bar = y < -30.0 || y > bh + 30.0;
        if off_bar {
            return match item {
                DragItem::Pin(_) => (DropAt::Unpin, None),
                DragItem::Task(_) | DragItem::Tray(_) => (DropAt::Nowhere, None),
            };
        }
        let pins = &self.layout.pins;
        let groups = shared(|s| s.pins.clone()).unwrap_or_default();
        // Onto a group or folder pin (its middle half).
        for (r, i) in pins {
            if item == DragItem::Pin(*i) || x < r.x + r.w * 0.25 || x > r.x + r.w * 0.75 {
                continue;
            }
            // Asked only for the pin under the pointer: it can touch the disk.
            if groups.get(*i).is_some_and(|p| p.group || p.is_folder()) {
                return (DropAt::Group(*i), None);
            }
            // Onto the middle of a plain pin: the two become a group.
            if x >= r.x + r.w * 0.3 && x <= r.x + r.w * 0.7 {
                return (DropAt::Merge(*i), None);
            }
        }
        let b = self.layout.beckon;
        let pins_end = pins.last().map_or(b.x + b.w, |(r, _)| r.x + r.w);
        let in_pins = x >= b.x && x <= pins_end + 12.0;
        if in_pins || matches!(item, DragItem::Pin(_)) {
            let slot = pins.iter().filter(|(r, _)| r.x + r.w / 2.0 < x).count();
            let line = pins.get(slot).map_or(pins_end + 1.0, |(r, _)| r.x);
            return (DropAt::Pins(slot), Some(line));
        }
        let tasks = &self.layout.tasks;
        if tasks.is_empty() {
            return (DropAt::Nowhere, None);
        }
        let slot = tasks.iter().filter(|(r, _)| r.x + r.w / 2.0 < x).count();
        let line = tasks
            .get(slot)
            .map_or_else(|| tasks.last().map_or(x, |(r, _)| r.x + r.w), |(r, _)| r.x);
        (DropAt::Tasks(slot), Some(line))
    }

    /// The windows each window button stands for, in the order of the buttons.
    fn button_windows(&self) -> Vec<Vec<isize>> {
        let l = &self.layout;
        let windows = |h: isize| match group_of(&l.members, util::isize_to_hwnd(h)) {
            [] => vec![h],
            m => m.to_vec(),
        };
        l.tasks.iter().map(|(_, h)| windows(*h)).collect()
    }

    /// Where a tray icon dropped at x (DIPs) would go among this bar's tray
    /// icons, and where to draw the insertion line. Nowhere if the bar shows
    /// no tray.
    fn tray_slot_at(&self, x: f32) -> (DropAt, Option<f32>) {
        let mut icons: Vec<RectF> = self.layout.tray.iter().map(|(r, _)| *r).collect();
        icons.sort_by(|a, b| a.x.total_cmp(&b.x));
        if icons.is_empty() {
            // Every icon is hidden: drop next to the ^ button, on the side the
            // icons go (right of it on a docked bar, left on a centered one).
            return match self.layout.overflow {
                Some(r) if self.mode == BarMode::Centered => (DropAt::Tray(0), Some(r.x - 1.0)),
                Some(r) => (DropAt::Tray(0), Some(r.x + r.w + 1.0)),
                None => (DropAt::Nowhere, None),
            };
        }
        let slot = icons.iter().filter(|r| r.x + r.w / 2.0 < x).count();
        let line = icons
            .get(slot)
            .map_or_else(|| icons.last().map_or(x, |r| r.x + r.w), |r| r.x);
        (DropAt::Tray(slot), Some(line))
    }

    /// Whether this bar shows the tray (its icons or the ^ button).
    fn shows_tray(&self) -> bool {
        !self.layout.tray.is_empty() || self.layout.overflow.is_some()
    }

    /// This bar's task buttons (one per app, or per window with grouping off),
    /// each button's windows, the running windows of each pin, and Beckon's
    /// settings window, which has a place of its own.
    #[allow(clippy::type_complexity)]
    fn grouped(
        &self,
        cfg: &crate::config::Bar,
    ) -> (
        Vec<crate::winlist::WindowInfo>,
        Vec<(isize, Vec<isize>)>,
        Vec<Vec<isize>>,
        Option<crate::winlist::WindowInfo>,
    ) {
        let mut all = crate::winlist::windows();
        let on_bar = |t: &crate::winlist::WindowInfo| {
            cfg.task_scope == TaskScope::All || t.monitor == self.monitor.handle
        };
        let settings = all
            .iter()
            .position(|t| crate::settings::icon_color(t.hwnd).is_some())
            .map(|i| all.remove(i))
            .filter(on_bar);
        let mut tasks: Vec<crate::winlist::WindowInfo> =
            all.iter().filter(|t| on_bar(t)).cloned().collect();
        apply_task_order(&mut tasks);
        let pins = if cfg.hide_pins {
            Vec::new()
        } else {
            shared(|s| s.pins.clone()).unwrap_or_default()
        };
        let g = crate::appgroup::build(&tasks, &all, &pins, cfg.group_windows);
        let members = g
            .tasks
            .iter()
            .map(|t| (t.rep.hwnd.0 as isize, t.members.clone()))
            .collect();
        (
            g.tasks.into_iter().map(|t| t.rep).collect(),
            members,
            g.pinned,
            settings,
        )
    }

    /// The main monitor (the one at the origin) shows the tray by default.
    fn is_main(&self) -> bool {
        self.monitor.rect.left == 0 && self.monitor.rect.top == 0
    }

    fn scale(&self) -> f32 {
        self.monitor.scale()
    }

    /// The window's rectangle; docked bars also reserve the space.
    fn wanted_rect(&self, cfg: &config::Bar) -> RECT {
        let s = self.scale();
        let h = (cfg.clamped_height() as f32 * s).round() as i32;
        let m = self.monitor.rect;
        match self.mode {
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
                let space = work.right - work.left;
                let need = self.bar_px();
                let width = if self.roomy {
                    let most = (m.right - m.left) * max_width_pct(cfg) / 100;
                    roomy_width(space, most, need)
                } else {
                    need
                };
                let left = work.left + (space - width) / 2;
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
        }
    }

    /// Computes the window rectangle and moves the window there.
    fn position(&mut self, cfg: &config::Bar) {
        self.rect = self.wanted_rect(cfg);
        self.full_rect = self.bar_rect();
        self.reach = self.wanted_reach(self.rect);
        self.rest_offset();
        self.move_window();
        self.clip_window();
    }

    /// The width of a centered bar in pixels.
    fn bar_px(&self) -> i32 {
        (self.cur_w * self.scale()).round().max(1.0) as i32
    }

    /// The part of the window's rectangle the bar fills.
    fn bar_rect(&self) -> RECT {
        let mut r = self.rect;
        if self.roomy {
            let (left, right) = middle(r.right - r.left, self.bar_px());
            (r.left, r.right) = (self.rect.left + left, self.rect.left + right);
        }
        r
    }

    /// How far the window should go past `rect` toward the screen edge. Only
    /// where nothing shows there: blur would, and a window without room to
    /// spare has its corners rounded by Windows.
    fn wanted_reach(&self, rect: RECT) -> i32 {
        if !self.roomy {
            return 0;
        }
        let work = self.monitor.work;
        let gap = if self.edge == Edge::Bottom {
            work.bottom - rect.bottom
        } else {
            rect.top - work.top
        };
        edge_reach(gap, self.scale())
    }

    /// The window's own rectangle: the bar's, and on to the screen edge.
    fn window_rect(&self) -> RECT {
        let mut r = self.rect;
        if self.edge == Edge::Bottom {
            r.bottom += self.reach;
        } else {
            r.top -= self.reach;
        }
        r
    }

    /// Where the drawing starts in the window, in pixels from its top.
    fn drawing_top(&self) -> i32 {
        if self.edge == Edge::Bottom {
            0
        } else {
            self.reach
        }
    }

    /// Cuts the window to the bar: beside it, the mouse belongs to what is
    /// behind. Nothing is drawn there, so it doesn't matter when this shows.
    fn clip_window(&self) {
        let (r, b) = (self.window_rect(), self.full_rect);
        let want = (b.left - r.left, b.right - r.left, r.bottom - r.top);
        if !self.roomy || self.clip.get() == Some(want) {
            return;
        }
        unsafe {
            let region = CreateRectRgn(want.0, 0, want.1, want.2);
            // Windows owns the region from here on, if it takes it.
            if SetWindowRgn(self.hwnd, Some(region), false) != 0 {
                self.clip.set(Some(want));
            } else {
                let _ = DeleteObject(region.into());
            }
        }
    }

    fn move_window(&self) {
        let rect = self.window_rect();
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

    /// Where on its way a sliding bar is, or where a resting one is.
    fn shown_now(&self) -> f32 {
        self.slide.map_or(self.shown, |r| r.now())
    }

    /// How far down the window the drawing is when the bar is `shown` (0 to
    /// 1), in pixels.
    /// Sliding moves the drawing inside the window, never the window: a
    /// window pushed past the screen edge shows on the monitor next to it,
    /// and window regions don't clip composition content.
    fn slide_offset(&self, shown: f32) -> f32 {
        let rest = self.drawing_top() as f32;
        if self.mode == BarMode::Docked || shown >= 1.0 {
            return rest;
        }
        let (rect, m) = (self.full_rect, self.monitor.rect);
        // Slide toward (and past) the screen edge.
        let travel = rect.bottom - rect.top
            + if self.edge == Edge::Bottom {
                m.bottom - rect.bottom
            } else {
                rect.top - m.top
            };
        let off = (1.0 - shown) * travel as f32;
        if self.edge == Edge::Bottom {
            rest + off
        } else {
            rest - off
        }
    }

    /// Puts the drawing where a bar that isn't sliding has it.
    fn rest_offset(&self) {
        if let (Some(surface), None) = (self.surface.as_ref(), self.slide) {
            surface.set_offset(0.0, self.slide_offset(self.shown).round());
        }
    }

    /// The monitor of another monitor's bar under (x, y) (this bar's DIPs).
    fn other_bar_monitor(&self, x: f32, y: f32) -> Option<isize> {
        let s = self.scale();
        let pt = POINT {
            x: self.rect.left + (x * s) as i32,
            y: self.rect.top + (y * s) as i32,
        };
        unsafe {
            let w = WindowFromPoint(pt);
            if w.is_invalid() || w == self.hwnd {
                return None;
            }
            if crate::util::class_name(w) != CLASS {
                return None;
            }
            let m = windows::Win32::Graphics::Gdi::MonitorFromWindow(
                w,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
            );
            (m != self.monitor.handle).then_some(m.0 as isize)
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

    /// A new bar on a monitor with a full-screen app starts out of its way.
    fn start_hidden(&mut self, cfg: &config::Bar) {
        if !self.auto_hides(cfg) {
            self.away = crate::gamemode::shown_on(self.monitor.handle);
            if self.away {
                self.note("a full-screen app is there");
            }
        } else if crate::gamemode::active_on(self.monitor.handle) {
            self.shown = 0.0;
            self.show_target = 0.0;
            self.visible = false;
            self.rest_offset();
            self.note("a full-screen app has the focus there");
        }
    }

    /// The bar came up or went away: keeps the reason.
    fn note(&mut self, because: &'static str) {
        self.because = because;
        crate::trail::note(format!(
            "bar {} {}: {because}",
            self.monitor.number,
            match self.away || self.show_target <= 0.0 {
                true => "goes",
                false => "comes up",
            }
        ));
    }

    /// Whether typing on this monitor slides the bar away: it is up, floats
    /// over windows (a docked bar has its own space), and isn't being used.
    fn hides_for_typing(&self) -> bool {
        self.show_target > 0.0
            && matches!(self.mode, BarMode::Centered | BarMode::Floating)
            && !self.away
            && !self.forced
            && self.pressed.is_none()
            && self.drag.is_none()
    }

    /// Reads the monitor's free area again (another program's docked bar came,
    /// went or moved). True if it changed.
    fn read_work_area(&mut self) -> bool {
        let Some(work) = monitors::work_area(self.monitor.handle) else {
            return false;
        };
        std::mem::replace(&mut self.monitor.work, work) != work
    }

    /// Moves the window to where it belongs, resizing the surface to fit.
    fn place(&mut self, cfg: &config::Bar) {
        self.position(cfg);
        self.fit_surface();
    }

    fn fit_surface(&mut self) {
        let (w, h) = (
            self.rect.right - self.rect.left,
            self.rect.bottom - self.rect.top,
        );
        if let Some(Err(e)) = self.surface.as_mut().map(|s| s.resize(w as u32, h as u32)) {
            tracing::error!("bar resize failed: {e}");
        }
    }

    /// Like `place`, while drawing a frame: the window itself changes right
    /// before that frame is shown, so the two change together.
    fn place_with_frame(&mut self, cfg: &config::Bar) {
        let rect = self.wanted_rect(cfg);
        let reach = self.wanted_reach(rect);
        self.move_pending |= rect != self.rect || reach != self.reach;
        self.rect = rect;
        self.full_rect = self.bar_rect();
        self.reach = reach;
        self.fit_surface();
        self.clip_pending = true;
    }

    /// Slides the bar to `show_target`. The slide itself starts from a posted
    /// message, after whatever is repainting the bar right now is done.
    fn start_slide(&mut self) {
        self.wake();
        if !self.animating {
            self.animating = true;
            // Sliding only moves the drawing, so raise the bar above other
            // topmost windows once, here.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_BAR_SLIDE, WPARAM(0), LPARAM(0));
        }
    }

    /// Hands the slide to the compositor and sets the timer for its end.
    fn run_slide(&mut self) {
        let (from, to) = (self.shown_now(), self.show_target);
        let far = (to - from).abs();
        if !self.animating || far == 0.0 || !anim::enabled() {
            return self.end_slide();
        }
        let (full, curve) = if to > from {
            (anim::BAR_IN_MS, Curve::Out)
        } else {
            (anim::BAR_OUT_MS, Curve::In)
        };
        // Turned around midway: less far to go, but never a jerk.
        let ms = (full as f32 * far.max(0.5)) as u32;
        if let Some(surface) = self.surface.as_ref() {
            surface.slide_y(self.slide_offset(from), self.slide_offset(to), ms, curve);
        }
        self.slide = Some(Run::new(from, to, ms, curve));
        unsafe {
            // A little later: the compositor starts at its next frame.
            SetTimer(Some(self.hwnd), TIMER_ANIM, ms + 30, None);
        }
    }

    /// The bar is where it was going.
    fn end_slide(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
        }
        self.slide = None;
        self.shown = self.show_target;
        self.animating = false;
        self.rest_offset();
        if self.shown <= 0.0 && self.visible {
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// Slides the bar away from under the pointer.
    fn slide_out(&mut self) {
        self.show_target = 0.0;
        self.hover = None;
        self.tracking = false;
        self.edge_since = None;
        self.show_marks();
        self.start_slide();
    }

    /// Starts sliding the bar in. Returns true if it was hidden or hiding.
    fn reveal(&mut self) -> bool {
        if self.away || self.show_target >= 1.0 {
            return false;
        }
        // A game has the focus here: only a key press (force_reveal) brings it.
        if !self.forced && crate::gamemode::active_on(self.monitor.handle) {
            return false;
        }
        self.show_target = 1.0;
        self.typed_away = false;
        if !self.visible {
            self.visible = true;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
        self.start_slide();
        true
    }

    /// `reveal`, with the reason.
    fn reveal_for(&mut self, because: &'static str) -> bool {
        let comes = self.reveal();
        if comes {
            self.note(because);
        }
        comes
    }

    /// Brings the bar up for a menu opened by key or gesture, even over a
    /// fullscreen app, and keeps it on top while the menu is open.
    fn force_reveal(&mut self) {
        self.wake();
        self.last_inside = std::time::Instant::now();
        let hidden = self.away || self.show_target <= 0.0;
        if self.away || crate::gamemode::active_on(self.monitor.handle) {
            self.away = false;
            self.forced = true;
        }
        self.reveal();
        if hidden {
            self.note(match self.forced {
                true => "asked for, over a full-screen app",
                false => "asked for by key, menu or click",
            });
        }
        // Bars that don't auto-hide keep show_target at 1, so `reveal` leaves
        // them alone: this shows them.
        self.visible = true;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    /// Auto-hide check, every 100 ms. Returns true if the bar started moving.
    fn poll(&mut self, cfg: &config::Bar) -> bool {
        // A reveal asked for while the bar list was busy.
        if let Some(pt) = PENDING_REVEAL.with(|c| c.get()) {
            if self.on_monitor(pt) {
                PENDING_REVEAL.with(|c| c.set(None));
                self.force_reveal();
                return true;
            }
        }
        let monitor = self.monitor.handle;
        if self.forced && !menu_on(monitor) {
            // The menu that brought the bar over a full-screen app has closed.
            self.forced = false;
        }
        if self.auto_hides(cfg) {
            // An app that goes full screen under the pointer has the bar slide
            // away too, without waiting for the pointer to leave.
            if self.show_target > 0.0
                && !self.forced
                && self.pressed.is_none()
                && self.drag.is_none()
                && crate::gamemode::active_on(monitor)
                && !menu_on(monitor)
            {
                self.gave_way = true;
                self.slide_out();
                self.note("a full-screen app has the focus there");
                return true;
            }
        } else if !self.forced {
            // A bar that is always up steps aside for as long as the monitor
            // shows a full-screen app, wherever the focus is.
            // The app's own menus don't bring the bar back over it.
            let away = crate::gamemode::shown_on(monitor)
                && !panel_on(monitor)
                && (self.away || !native_menu_on(monitor));
            if away != self.away {
                self.away = away;
                self.gave_way = away;
                self.note(match away {
                    true => "a full-screen app is there",
                    false => "no full-screen app in front there, or a panel is open",
                });
                if away {
                    self.hover = None;
                    self.tracking = false;
                }
                if self.visible {
                    unsafe {
                        let _ =
                            ShowWindow(self.hwnd, if away { SW_HIDE } else { SW_SHOWNOACTIVATE });
                    }
                }
            }
        }
        if self.away {
            return false;
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        // Fresh from the mouse hook: Windows may not have moved the pointer
        // there yet.
        if let Some((at, when)) = AT_EDGE.with(|c| c.get()) {
            if when.elapsed().as_millis() > 50 {
                AT_EDGE.with(|c| c.set(None));
            } else if self.on_monitor(pushed_back(
                self.monitor.rect,
                self.edge == Edge::Bottom,
                at,
            )) {
                pt = pushed_back(self.monitor.rect, self.edge == Edge::Bottom, at);
            }
        }
        if self.typed_away && rests_since_typing(pt) {
            return false;
        }
        let now = std::time::Instant::now();
        let m = self.monitor.rect;
        let bottom = self.edge == Edge::Bottom;
        // Using keys and mouse together must not slide the bar in and out.
        let typing = self.typed_away && typing_now();
        if !self.auto_hides(cfg) {
            // Only typing slides this bar away, and the pointer moved since.
            return self.show_target <= 0.0
                && (!typing || keeps_up(self.full_rect, m, bottom, pt))
                && self.reveal_for("typing is over");
        }
        let at_edge = if self.shared_edge {
            // The pointer only passes over this edge: wait for it to rest.
            if in_edge_strip(m, bottom, SHARED_EDGE_PX, pt) {
                let since = *self.edge_since.get_or_insert(now);
                now.duration_since(since).as_millis() >= SHARED_EDGE_REST_MS
            } else {
                self.edge_since = None;
                false
            }
        } else {
            in_edge_strip(m, bottom, 1, pt)
        };
        // The strip between the bar and the screen edge counts as inside, so
        // a pointer parked at the very edge keeps the bar up. The edge brings
        // the bar up anywhere along it, so a pointer resting on the edge keeps
        // it up too, even away from the (narrower) bar; otherwise the bar hid
        // after the delay and the edge brought it straight back.
        // (`held` asks Windows for open menus, so not for a hidden bar.)
        if self.show_target > 0.0 {
            // Not under something being dragged off it, either.
            if keeps_up(self.full_rect, m, bottom, pt) || self.drag.is_some() {
                self.last_inside = now;
            } else if let Some((next, more)) = holding(self.monitor.handle) {
                self.held_until = now + ms(next + more);
            }
        }
        if self.show_target <= 0.0 {
            let reveal = at_edge || (cfg.smart_hide && !typing && !self.overlapped());
            if reveal {
                self.edge_since = None;
                self.last_inside = now;
                return self.reveal_for(match at_edge {
                    true => "the pointer is at the screen edge",
                    false => "no window overlaps it",
                });
            }
            return false;
        }
        if self.stays_for(cfg, now).is_zero() && (!cfg.smart_hide || self.overlapped()) {
            self.show_target = 0.0;
            crate::trayui::hide_tip();
            self.start_slide();
            self.note("the pointer left it");
            return true;
        }
        false
    }

    /// How long a shown auto-hide bar still stays if the pointer keeps away.
    fn stays_for(&self, cfg: &config::Bar, now: std::time::Instant) -> std::time::Duration {
        stays_for(self.last_inside, cfg.hide_delay_ms, self.held_until, now)
    }

    /// Back to the fast check, if the bar sleeps.
    fn wake(&self) {
        wake(|h, _| h == self.hwnd.0 as isize);
    }

    /// After a check: a bar with nothing to watch slows its check down to once
    /// a second, and an event speeds it up again: a hidden auto-hide bar wakes
    /// when the pointer touches its edge, a shown one when the pointer leaves
    /// it, a docked one when the focus changes.
    fn pace_poll(&mut self, cfg: &config::Bar) {
        if self.animating || self.forced || PENDING_REVEAL.with(|c| c.get()).is_some() {
            return;
        }
        let (m, bottom) = (self.monitor.rect, self.edge == Edge::Bottom);
        let wake = if !self.auto_hides(cfg) {
            if self.typed_away && typing_now() && typed_at().is_none() {
                // Coming back as soon as typing pauses.
                return;
            }
            Wake::Focus
        } else if cfg.smart_hide || !crate::mouse::hook_live() || util::admin_in_front() {
            return;
        } else if self.show_target <= 0.0 {
            if self.edge_since.is_some() {
                // The pointer is resting at a shared edge.
                unsafe {
                    SetTimer(Some(self.hwnd), TIMER_POLL, POLL_FAST_MS, None);
                }
                return;
            }
            Wake::AtEdge {
                m,
                bottom,
                shared: self.shared_edge,
            }
        } else {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            if !keeps_up(self.full_rect, m, bottom, pt) {
                // The hide delay is running: keep checking. While something
                // holds the bar open (Settings, a menu) there is only the
                // end of the hold to notice, which needs no 10 checks a second.
                let next = holding(self.monitor.handle).map_or_else(
                    || {
                        // The last one comes when the delay is over.
                        let left = self.stays_for(cfg, std::time::Instant::now());
                        (left.as_millis() as u32 + 1).min(POLL_FAST_MS)
                    },
                    |(next, _)| next,
                );
                unsafe {
                    SetTimer(Some(self.hwnd), TIMER_POLL, next, None);
                }
                return;
            }
            Wake::Leaves {
                r: self.full_rect,
                m,
                bottom,
                shared: self.shared_edge,
            }
        };
        let h = self.hwnd.0 as isize;
        let mut bars = sleeping();
        if let Some(e) = bars.iter_mut().find(|x| x.0 == h) {
            e.1 = wake;
            return;
        }
        bars.retain(|x| unsafe { IsWindow(Some(HWND(x.0 as *mut _))).as_bool() });
        bars.push((h, wake));
        drop(bars);
        // The pointer may have got there just before the hook knew to look.
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let missed = wake.by_pointer(pt).is_some() && typed_at().is_none();
        if missed {
            sleeping().retain(|x| x.0 != h);
        }
        let ms = if missed { POLL_FAST_MS } else { POLL_SLOW_MS };
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_POLL, ms, None);
        }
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

    /// A point in the window (client pixels) in DIPs on the bar.
    fn on_bar(&self, x: f32, y: f32) -> (f32, f32) {
        let s = self.scale();
        (x / s, (y - self.drawing_top() as f32) / s)
    }

    /// The button at (x, y). The bar is one row of buttons as tall as the
    /// window: the strips above and below them, down to the very edge of the
    /// screen, belong to them too, and so do the bar's two ends.
    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let s = self.scale();
        let h = self.size_dips().1;
        let reach = self.reach as f32 / s;
        let (above, below) = if self.edge == Edge::Bottom {
            (0.0, reach)
        } else {
            (reach, 0.0)
        };
        if y < -above || y >= h + below {
            return None;
        }
        let y = h / 2.0;
        let left = (self.full_rect.left - self.rect.left) as f32 / s;
        let right = (self.full_rect.right - self.rect.left) as f32 / s;
        let x = off_the_ends(x, left, right);
        if let Some((_, h)) = self.layout.tasks.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Task(*h));
        }
        if let Some((_, i)) = self.layout.pins.iter().find(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Pin(*i));
        }
        if self.layout.desktops.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Desktops);
        }
        if self.layout.perf.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Perf);
        }
        if let Some(pl) = self.layout.player {
            if pl.more.is_some_and(|r| r.contains(x, y)) {
                return Some(Hit::MediaMore);
            }
            if pl.play.contains(x, y) {
                return Some(Hit::MediaPlay);
            }
            if pl.info.contains(x, y) {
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
        if self.layout.volume.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Volume);
        }
        if let Some(i) = self.layout.batteries.iter().position(|r| r.contains(x, y)) {
            return Some(Hit::Battery(i));
        }
        if self.layout.privacy.is_some_and(|r| r.contains(x, y)) {
            return Some(Hit::Privacy);
        }
        if self.layout.settings.is_some_and(|(r, _)| r.contains(x, y)) {
            return Some(Hit::Settings);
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
    /// What the bar shows, from the last change (see `Model`).
    fn model(&mut self) -> Option<std::rc::Rc<Model>> {
        if let Some(m) = &self.model {
            return Some(m.clone());
        }
        let (cfg, theme) = shared(|s| {
            (
                s.cfg.for_monitor(self.monitor.number, self.is_main()),
                s.theme,
            )
        })?;
        let (tasks, members, pin_windows, settings) = self.grouped(&cfg);
        let (tray_shown, tray_hidden) = if !cfg.hide_tray {
            crate::tray::icons()
        } else {
            (Vec::new(), Vec::new())
        };
        let pins = if cfg.hide_pins {
            Vec::new()
        } else {
            shared(|s| s.pins.clone()).unwrap_or_default()
        };
        let m = std::rc::Rc::new(Model {
            desk: desktops_shown(&cfg),
            batteries: crate::battery::for_bar(&cfg).0,
            cfg,
            theme,
            tasks,
            members,
            pin_windows,
            settings,
            tray_shown,
            tray_hidden,
            pins,
        });
        self.model = Some(m.clone());
        Some(m)
    }

    fn render(&mut self) -> bool {
        self.step_press();
        if self.mode == BarMode::Centered {
            return self.render_centered();
        }
        let Some(m) = self.model() else {
            return true;
        };
        let (cfg, theme) = (&m.cfg, m.theme);
        let (w, h) = self.size_dips();
        let floating = self.mode == BarMode::Floating;
        let pad = PAD;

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
        let (tasks, members, pin_windows) = (&m.tasks, &m.members, &m.pin_windows);
        let active = crate::winlist::active();
        let (tray_shown, tray_hidden) = (&m.tray_shown, &m.tray_hidden);
        let has_tray = crate::tray::is_running();
        let origin = (self.rect.left, self.rect.top);
        let scale = self.scale();

        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let now = std::time::Instant::now();
        let mut glide = std::mem::take(&mut self.glide);
        // Icons and window buttons glide to new places (measured from the
        // middle of the bar).
        let mut at = |p: &crate::render::Painter, key: u64, r: RectF| {
            p.begin_shift(r, glide.place(key, r.x + r.w / 2.0 - w / 2.0, now))
        };
        let press = self.press;
        let give = |hit: Hit| press_scale(press, hit);
        let date = self.date.clone();
        let mut clock = RectF::default();
        let mut task_rects: Vec<(RectF, isize)> = Vec::new();
        let mut tray_rects: Vec<(RectF, u64)> = Vec::new();
        let mut overflow_rect: Option<RectF> = None;
        let mut bell = RectF::default();
        let mut volume_rect = None;
        let mut privacy_rect = None;
        let mut battery_rects: Vec<RectF> = Vec::new();
        let mut settings_rect = None;
        let privacy = privacy_shown(cfg);
        let bar_pins = &m.pins;
        let open_pin = crate::folders::open_pin();
        let mut pin_rects: Vec<(RectF, usize)> = Vec::new();
        let desk = m.desk;
        let mut desk_rect: Option<RectF> = None;
        let player = player_shown(cfg);
        let mut player_rects: Option<PlayerRects> = None;
        let perf = perf_shown(cfg);
        let mut perf_rect: Option<RectF> = None;
        let ok = surface.draw(self.monitor.dpi as f32, |p| {
            let bg = RectF::new(0.0, 0.0, w, h);
            let radius = if floating { 8.0 } else { 0.0 };
            // No outline: Yae doesn't want one.
            p.fill_round_rect(bg, radius, theme.bar_bg);

            let (cx, cy) = (beckon.x + beckon.w / 2.0, beckon.y + beckon.h / 2.0);
            p.scaled(beckon, give(Hit::Beckon), || {
                p.stroke_circle(cx, cy, beckon.h * 0.27, theme.accent, 1.8);
                p.fill_circle(cx, cy, beckon.h * 0.10, theme.accent);
            });
            if crate::update::available().is_some() {
                p.fill_circle(beckon.x + beckon.w - 6.0, beckon.y + 6.0, 3.5, theme.accent);
            }
            let mut pins_end = beckon.x + beckon.w;
            for (i, pin) in bar_pins.iter().enumerate() {
                let r = RectF::new(pins_end + 2.0, pad, beckon.w, beckon.h);
                pins_end = r.x + r.w;
                if open_pin == Some(i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                }
                let running = pin_windows.get(i).map(Vec::as_slice).unwrap_or(&[]);
                if group_active(running, active) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                crate::badges::draw_attention(p, r, running);
                p.scaled(r, give(Hit::Pin(i)), || draw_pin(p, pin, r, &theme));
                draw_pin_running(
                    p,
                    r,
                    running,
                    active,
                    self.edge == Edge::Bottom,
                    16.0,
                    &theme,
                );
                pin_rects.push((r, i));
            }
            if let Some((_, cur)) = desk {
                let r = RectF::new(pins_end + 2.0, pad, beckon.w, beckon.h);
                pins_end = r.x + r.w;
                p.scaled(r, give(Hit::Desktops), || draw_desktops(p, r, cur, &theme));
                desk_rect = Some(r);
            }

            let text_w = if two_lines {
                p.measure(&self.time, time_size, 400)
                    .max(p.measure(&date, date_size, 400))
            } else {
                p.measure(&clock_text, time_size, 400)
            };
            let cw = if cfg.hide_clock {
                0.0
            } else {
                text_w.ceil() + 20.0
            };
            clock = RectF::new(w - pad - cw, pad, cw, h - 2.0 * pad);

            // Right group, right to left: Beckon's settings while open, bell,
            // tray icons, overflow chevron.
            let cell = (h - 2.0 * pad).clamp(24.0, (tray_icon() + 14.0).max(30.0));
            let mut x = clock.x - 2.0;
            if let Some(win) = &m.settings {
                let r = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
                x -= cell;
                at(p, spot(Hit::Settings), r);
                let bottom = self.edge == Edge::Bottom;
                draw_settings(p, r, win, give(Hit::Settings), bottom, 16.0, &theme);
                p.end_shift();
                settings_rect = Some((r, win.hwnd.0 as isize));
            }
            bell = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
            at(p, spot(Hit::Bell), bell);
            p.scaled(bell, give(Hit::Bell), || {
                p.glyph('\u{E7E7}', bell, 14.0 * ui_k(), theme.text)
            });
            if crate::notes::count() > 0 {
                p.fill_circle(
                    bell.x + bell.w / 2.0 + 6.0,
                    bell.y + bell.h / 2.0 - 6.0,
                    3.5,
                    theme.accent,
                );
            }
            p.end_shift();
            x = bell.x - 4.0;
            if cfg.volume_icon {
                let r = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
                x -= cell;
                at(p, spot(Hit::Volume), r);
                p.scaled(r, give(Hit::Volume), || draw_volume(p, r, &theme));
                p.end_shift();
                volume_rect = Some(r);
            }
            for b in m.batteries.iter().rev() {
                let bw = battery_width(p.measure(&battery_text(b), PERF_SIZE, 400));
                let r = RectF::new(x - bw, pad, bw, h - 2.0 * pad);
                x -= bw;
                at(p, battery_spot(b), r);
                draw_battery(p, r, b, &theme);
                p.end_shift();
                battery_rects.push(r);
            }
            battery_rects.reverse();
            if let Some(u) = &privacy {
                let r = RectF::new(x - cell, pad, cell, h - 2.0 * pad);
                x -= cell;
                at(p, spot(Hit::Privacy), r);
                draw_privacy(p, r, u, &theme);
                p.end_shift();
                privacy_rect = Some(r);
            }
            let tw = tray_slot();
            for icon in tray_shown.iter().rev() {
                let r = RectF::new(x - tw, pad, tw, h - 2.0 * pad);
                x -= tw;
                at(p, spot(Hit::Tray(icon.id)), r);
                let ti = tray_icon();
                let ir = RectF::new(r.x + (r.w - ti) / 2.0, r.y + (r.h - ti) / 2.0, ti, ti);
                if let Some(b) = crate::icons::for_hicon(icon.cache_key(), icon.hicon(), p.px(ti)) {
                    p.scaled(ir, give(Hit::Tray(icon.id)), || p.bitmap(&b, ir, 1.0));
                }
                p.end_shift();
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
                at(p, spot(Hit::Overflow), r);
                let up = self.edge == Edge::Bottom;
                let g = if up { '\u{E70E}' } else { '\u{E70D}' };
                p.scaled(r, give(Hit::Overflow), || p.glyph(g, r, 11.0, theme.text));
                p.end_shift();
                overflow_rect = Some(r);
            }
            if let Some(np) = &player {
                let r = RectF::new(x - PLAYER_W - 6.0, pad, PLAYER_W, h - 2.0 * pad);
                x = r.x;
                at(p, spot(Hit::MediaInfo), r);
                player_rects = Some(draw_player(p, r, np, &theme));
                p.end_shift();
            }
            if let Some(t) = &perf {
                let pw = p.measure(t, PERF_SIZE, 400).ceil() + 16.0;
                let r = RectF::new(x - pw - 6.0, pad, pw, h - 2.0 * pad);
                x = r.x;
                at(p, spot(Hit::Perf), r);
                draw_perf(p, r, t, &theme);
                p.end_shift();
                perf_rect = Some(r);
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
                let grp = group_of(members, t.hwnd);
                let is_active = group_active(grp, active);
                at(p, spot(hit), r);
                if is_active {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                crate::badges::draw_attention(p, r, grp);
                let icon = crate::render::bar_icon();
                let ix = if labels {
                    r.x + 8.0
                } else {
                    r.x + (r.w - icon) / 2.0
                };
                let ir = RectF::new(ix, r.y + (r.h - icon) / 2.0, icon, icon);
                p.scaled(ir, give(hit), || draw_task_icon(p, t, ir, grp, &theme));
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
                let py = if self.edge == Edge::Bottom {
                    r.y + r.h - 3.0
                } else {
                    r.y
                };
                draw_running(p, r, py, grp.len(), is_active, 16.0, 6.0, &theme);
                p.end_shift();
                task_rects.push((r, t.hwnd.0 as isize));
            }
            if cfg.hide_clock {
            } else if two_lines {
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
            draw_drag(p, self.drag, &pin_rects, h, &theme);
        });
        self.gliding = glide.end_frame(now);
        self.glide = glide;
        self.layout = Layout {
            beckon,
            clock,
            tasks: task_rects,
            tray: tray_rects,
            overflow: overflow_rect,
            bell,
            volume: volume_rect,
            task_more: None,
            pins: pin_rects,
            desktops: desk_rect,
            player: player_rects,
            perf: perf_rect,
            privacy: privacy_rect,
            batteries: battery_rects,
            settings: settings_rect,
            task_hidden: Vec::new(),
            members: members.clone(),
            pin_windows: pin_windows.clone(),
        };
        ok
    }

    /// The centered pill: everything as icons in one group in the middle of the
    /// edge, as wide as its contents (up to a share of the monitor).
    fn render_centered(&mut self) -> bool {
        let Some(m) = self.model() else {
            return true;
        };
        let (cfg, theme) = (&m.cfg, m.theme);
        let s = self.scale();
        let h = cfg.clamped_height() as f32;
        let pad = PAD;
        let cell = (h - 2.0 * pad).clamp(20.0, 56.0);
        let clock_size = 12.5 * ui_k().min(1.4);

        let (tasks, members, pin_windows) = (&m.tasks, &m.members, &m.pin_windows);
        let active = crate::winlist::active();
        let (tray_shown, tray_hidden) = (&m.tray_shown, &m.tray_hidden);
        let has_overflow = crate::tray::is_running() && !tray_hidden.is_empty();
        let clock_w = if cfg.hide_clock {
            0.0
        } else {
            crate::render::gfx()
                .and_then(|g| {
                    let f = g.text_format(clock_size, 400, true)?;
                    Some(g.measure(&self.time, &f))
                })
                .unwrap_or(40.0)
                .ceil()
                + 16.0
        };

        // Width: Beckon button, tasks, divider, tray, chevron, bell, settings, clock.
        let privacy = privacy_shown(cfg);
        let right_cells = has_overflow as usize
            + 1
            + cfg.volume_icon as usize
            + privacy.is_some() as usize
            + m.settings.is_some() as usize;
        let divider = 9.0;
        let bar_pins = &m.pins;
        let open_pin = crate::folders::open_pin();
        let pins_w = if bar_pins.is_empty() {
            0.0
        } else {
            bar_pins.len() as f32 * cell + 4.0
        };
        let desk = m.desk;
        let desk_w = if desk.is_some() { cell + 4.0 } else { 0.0 };
        let player = player_shown(cfg);
        let player_w = if player.is_some() {
            PLAYER_W + 6.0
        } else {
            0.0
        };
        let perf = perf_shown(cfg);
        let perf_w = perf
            .as_ref()
            .and_then(|t| {
                let g = crate::render::gfx()?;
                let f = g.text_format(PERF_SIZE, 400, true)?;
                Some(g.measure(t, &f).ceil() + 16.0 + 6.0)
            })
            .unwrap_or(0.0);
        let battery_w: Vec<f32> = m
            .batteries
            .iter()
            .map(|b| {
                let text = crate::render::gfx().and_then(|g| {
                    let f = g.text_format(PERF_SIZE, 400, true)?;
                    Some(g.measure(&battery_text(b), &f))
                });
                battery_width(text.unwrap_or(30.0))
            })
            .collect();
        let fixed = pad
            + cell
            + 4.0
            + pins_w
            + desk_w
            + player_w
            + perf_w
            + battery_w.iter().sum::<f32>()
            + divider
            + right_cells as f32 * cell
            + tray_shown.len() as f32 * tray_slot()
            + 2.0
            + clock_w
            + pad;
        let mon_w = (self.monitor.rect.right - self.monitor.rect.left) as f32 / s;
        let max_w = mon_w * max_width_pct(cfg) as f32 / 100.0;
        let n = tasks.len();
        // Buttons hug their icon so the bar doesn't spread out with empty space.
        let full_task = if cfg.button_width > 0 {
            cfg.button_width as f32
        } else {
            cell.min(crate::render::bar_icon() + 16.0) + 4.0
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
        if self.surface.is_none() {
            return true;
        }
        let now = std::time::Instant::now();
        let mut glide = std::mem::take(&mut self.glide);
        // The pill's edges glide along with what is on it. The window is there
        // for the final size from the first frame, or for the old one until
        // the pill is done shrinking. With blur it is the window that shows
        // behind the icons, so there its edges move at once.
        let drawn = if self.roomy {
            want + 2.0 * glide.place(PILL, want / 2.0, now).dx
        } else {
            want
        };
        let need = if drawn > want + 0.5 {
            self.cur_w.max(want)
        } else {
            want
        };
        if !self.placed {
            self.placed = true;
            self.cur_w = want;
            self.place(cfg);
        } else if (need - self.cur_w).abs() > 0.5 {
            self.cur_w = need;
            self.place_with_frame(cfg);
        }

        let (w, _) = self.size_dips();
        // Where the bar is on the window once nothing moves, on whole pixels.
        let rest = if self.roomy {
            let (left, right) = middle((w * s).round() as i32, (want * s).round() as i32);
            RectF::new(left as f32 / s, 0.0, (right - left) as f32 / s, h)
        } else {
            RectF::new(0.0, 0.0, w, h)
        };
        let x0 = rest.x;
        let origin = (self.rect.left, self.rect.top);
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let press = self.press;
        let give = |hit: Hit| press_scale(press, hit);
        let edge_bottom = self.edge == Edge::Bottom;
        let time = self.time.clone();
        let mut layout = Layout::default();
        // Where things belong, from the middle of the bar (the window's width
        // changes around it).
        let mut at = |p: &crate::render::Painter, key: u64, r: RectF| {
            p.begin_shift(r, glide.place(key, r.x + r.w / 2.0 - w / 2.0, now))
        };
        let ok = surface.draw(self.monitor.dpi as f32, |p| {
            let grown = if (drawn - want).abs() < 0.5 {
                0.0
            } else {
                drawn - want
            };
            let bg = rest.inset(-grown / 2.0, 0.0);
            p.fill_round_rect(bg, 8.0, theme.bar_bg);
            let mut x = x0 + pad;

            let beckon = RectF::new(x, pad, cell, cell);
            at(p, spot(Hit::Beckon), beckon);
            let (cx, cy) = (beckon.x + beckon.w / 2.0, beckon.y + beckon.h / 2.0);
            p.scaled(beckon, give(Hit::Beckon), || {
                p.stroke_circle(cx, cy, beckon.h * 0.27, theme.accent, 1.8);
                p.fill_circle(cx, cy, beckon.h * 0.10, theme.accent);
            });
            if crate::update::available().is_some() {
                p.fill_circle(beckon.x + beckon.w - 6.0, beckon.y + 6.0, 3.5, theme.accent);
            }
            p.end_shift();
            layout.beckon = beckon;
            x += cell + 4.0;
            for (i, pin) in bar_pins.iter().enumerate() {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                at(p, pin_spot(pin), r);
                if open_pin == Some(i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                }
                let running = pin_windows.get(i).map(Vec::as_slice).unwrap_or(&[]);
                if group_active(running, active) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                crate::badges::draw_attention(p, r, running);
                p.scaled(r, give(Hit::Pin(i)), || draw_pin(p, pin, r, &theme));
                draw_pin_running(p, r, running, active, edge_bottom, 12.0, &theme);
                p.end_shift();
                layout.pins.push((r, i));
            }
            if !bar_pins.is_empty() {
                x += 4.0;
            }
            if let Some((_, cur)) = desk {
                let r = RectF::new(x, pad, cell, cell);
                x += cell + 4.0;
                at(p, spot(Hit::Desktops), r);
                p.scaled(r, give(Hit::Desktops), || draw_desktops(p, r, cur, &theme));
                p.end_shift();
                layout.desktops = Some(r);
            }

            for t in tasks.iter().take(shown_n) {
                let r = RectF::new(x + 1.0, pad, task_w - 2.0, cell);
                x += task_w;
                let hit = Hit::Task(t.hwnd.0 as isize);
                let grp = group_of(members, t.hwnd);
                let is_active = group_active(grp, active);
                at(p, spot(hit), r);
                if is_active {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                crate::badges::draw_attention(p, r, grp);
                let icon = crate::render::bar_icon();
                let ir = RectF::new(
                    r.x + (r.w - icon) / 2.0,
                    r.y + (r.h - icon) / 2.0,
                    icon,
                    icon,
                );
                p.scaled(ir, give(hit), || draw_task_icon(p, t, ir, grp, &theme));
                let py = if edge_bottom {
                    r.y + r.h - 2.5
                } else {
                    r.y - 0.5
                };
                draw_running(p, r, py, grp.len(), is_active, 12.0, 4.0, &theme);
                p.end_shift();
                layout.tasks.push((r, t.hwnd.0 as isize));
            }
            if more {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                at(p, spot(Hit::TaskMore), r);
                p.scaled(r, give(Hit::TaskMore), || {
                    p.glyph('\u{E712}', r, 12.0, theme.text)
                });
                p.end_shift();
                layout.task_more = Some(r);
                layout.task_hidden = tasks[shown_n..]
                    .iter()
                    .flat_map(|t| group_of(members, t.hwnd).to_vec())
                    .collect();
            }
            if let Some(np) = &player {
                let r = RectF::new(x + 6.0, pad, PLAYER_W, cell);
                x += PLAYER_W + 6.0;
                at(p, spot(Hit::MediaInfo), r);
                layout.player = Some(draw_player(p, r, np, &theme));
                p.end_shift();
            }
            if let Some(t) = &perf {
                let r = RectF::new(x + 6.0, pad, perf_w - 6.0, cell);
                x += perf_w;
                at(p, spot(Hit::Perf), r);
                draw_perf(p, r, t, &theme);
                p.end_shift();
                layout.perf = Some(r);
            }

            let line = RectF::new(x + 4.0, pad + cell * 0.2, 1.0, cell * 0.6);
            at(p, DIVIDER, line);
            p.fill_round_rect(line, 0.5, theme.bar_border);
            p.end_shift();
            x += divider;

            if let Some(u) = &privacy {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                at(p, spot(Hit::Privacy), r);
                draw_privacy(p, r, u, &theme);
                p.end_shift();
                layout.privacy = Some(r);
            }
            let tw = tray_slot();
            for icon in tray_shown {
                let r = RectF::new(x, pad, tw, cell);
                x += tw;
                at(p, spot(Hit::Tray(icon.id)), r);
                let ti = tray_icon();
                let ir = RectF::new(r.x + (r.w - ti) / 2.0, r.y + (r.h - ti) / 2.0, ti, ti);
                if let Some(b) = crate::icons::for_hicon(icon.cache_key(), icon.hicon(), p.px(ti)) {
                    p.scaled(ir, give(Hit::Tray(icon.id)), || p.bitmap(&b, ir, 1.0));
                }
                p.end_shift();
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
                at(p, spot(Hit::Overflow), r);
                let g = if edge_bottom { '\u{E70E}' } else { '\u{E70D}' };
                p.scaled(r, give(Hit::Overflow), || p.glyph(g, r, 11.0, theme.text));
                p.end_shift();
                layout.overflow = Some(r);
            }
            for (b, bw) in m.batteries.iter().zip(&battery_w) {
                let r = RectF::new(x, pad, *bw, cell);
                x += bw;
                at(p, battery_spot(b), r);
                draw_battery(p, r, b, &theme);
                p.end_shift();
                layout.batteries.push(r);
            }
            if cfg.volume_icon {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                at(p, spot(Hit::Volume), r);
                p.scaled(r, give(Hit::Volume), || draw_volume(p, r, &theme));
                p.end_shift();
                layout.volume = Some(r);
            }
            let bell = RectF::new(x, pad, cell, cell);
            x += cell;
            at(p, spot(Hit::Bell), bell);
            p.scaled(bell, give(Hit::Bell), || {
                p.glyph('\u{E7E7}', bell, 14.0 * ui_k(), theme.text)
            });
            if crate::notes::count() > 0 {
                p.fill_circle(
                    bell.x + bell.w / 2.0 + 6.0,
                    bell.y + bell.h / 2.0 - 6.0,
                    3.5,
                    theme.accent,
                );
            }
            p.end_shift();
            layout.bell = bell;
            if let Some(win) = &m.settings {
                let r = RectF::new(x, pad, cell, cell);
                x += cell;
                at(p, spot(Hit::Settings), r);
                draw_settings(p, r, win, give(Hit::Settings), edge_bottom, 12.0, &theme);
                p.end_shift();
                layout.settings = Some((r, win.hwnd.0 as isize));
            }
            x += 2.0;
            let clock = RectF::new(x, pad, clock_w, cell);
            at(p, spot(Hit::Clock), clock);
            if !cfg.hide_clock {
                p.text(&time, clock, clock_size, 400, true, theme.text);
            }
            p.end_shift();
            layout.clock = clock;
            draw_drag(p, self.drag, &layout.pins, h, &theme);
        });
        self.gliding = glide.end_frame(now);
        self.glide = glide;
        layout.members.clone_from(members);
        layout.pin_windows.clone_from(pin_windows);
        self.layout = layout;
        ok
    }

    /// Hover text for a bar item, if it has one (tray icons have their own).
    fn tip_text(&self, hit: Hit) -> Option<String> {
        match hit {
            Hit::Task(h) => crate::winlist::title_of(util::isize_to_hwnd(h)),
            Hit::Clock => Some(full_date()),
            Hit::Beckon => Some("Beckon".into()),
            Hit::Pin(i) => shared(|s| s.pins.get(i).map(|p| p.name.clone())).flatten(),
            Hit::Bell => Some("Notifications".into()),
            Hit::Settings => Some("Beckon settings".into()),
            Hit::Battery(i) => shared(|s| crate::battery::tip(&s.cfg, i)).flatten(),
            Hit::Perf => Some(crate::perf::tip(&crate::perf::latest())),
            Hit::Privacy => {
                let u = crate::privacy::current();
                let mut lines = Vec::new();
                if !u.mic.is_empty() {
                    lines.push(format!("Microphone in use: {}", u.mic.join(", ")));
                }
                if !u.camera.is_empty() {
                    lines.push(format!("Camera in use: {}", u.camera.join(", ")));
                }
                lines.push(if u.mic.is_empty() {
                    "Click for camera privacy settings".into()
                } else if crate::audio::mic_muted() == Some(true) {
                    "Click to unmute the microphone".into()
                } else {
                    "Click to mute the microphone".into()
                });
                Some(lines.join("\n"))
            }
            Hit::Volume => Some(match crate::audio::master() {
                Some((_, true)) => "Muted. Click for the volume mixer".into(),
                Some((v, false)) => format!("Volume {v}%. Click for the mixer"),
                None => "No sound output".into(),
            }),
            Hit::MediaMore => Some("All playing media".into()),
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

    /// The windows behind a task button or a running pin, most recent first.
    fn windows_of(&self, hit: Hit) -> Vec<HWND> {
        let list: Vec<isize> = match hit {
            Hit::Task(h) => self
                .layout
                .members
                .iter()
                .find(|(r, _)| *r == h)
                .map_or_else(|| vec![h], |(_, m)| m.clone()),
            Hit::Pin(i) => self.layout.pin_windows.get(i).cloned().unwrap_or_default(),
            Hit::Settings => self.layout.settings.iter().map(|(_, h)| *h).collect(),
            _ => Vec::new(),
        };
        list.into_iter().map(util::isize_to_hwnd).collect()
    }

    /// What a click on `hit` needs from this bar, read while the bar list is
    /// borrowed. The click itself runs later, in [`run_click`], after the
    /// borrow ends: launching a program, opening a menu or a panel can run a
    /// nested message loop, and a timer or message handled there that repaints
    /// the bars would find the list still borrowed (a panic before this split).
    fn click_plan(&self, hit: Hit) -> ClickPlan {
        ClickPlan {
            hit,
            windows: self.windows_of(hit).iter().map(|h| h.0 as isize).collect(),
            anchor: self.anchor_for(hit),
            above: self.edge == Edge::Bottom,
            media: self.layout.player.map(|l| l.id),
        }
    }

    /// Brings the pressed button's animation in line with what is pressed: it
    /// gives way under the pointer and springs back when let go.
    fn step_press(&mut self) {
        let pressed = self.pressed.filter(|h| gives_way(*h));
        self.press = match (pressed, self.press) {
            _ if !anim::enabled() => None,
            (Some(h), Some((was, run))) if was == h && run.end() < 1.0 => Some((h, run)),
            (Some(h), was) => {
                let from = press_scale(was, h);
                Some((h, Run::new(from, PRESSED, anim::PRESS_MS, Curve::Out)))
            }
            (None, Some((h, run))) if run.end() < 1.0 => {
                Some((h, Run::new(run.now(), 1.0, anim::RELEASE_MS, Curve::Out)))
            }
            (None, Some((_, run))) if run.done() => None,
            (None, was) => was,
        };
    }

    /// Whether the next frame shows the pressed button differently.
    fn pressing(&self) -> bool {
        self.press
            .is_some_and(|(_, run)| !run.done() || run.end() == 1.0)
    }

    /// Puts the highlight on the button under the pointer, and pulses on the
    /// pins of apps that are starting. The compositor shows both, so a pointer
    /// wandering over the bar doesn't have it drawn again and again.
    fn show_marks(&self) {
        let (Some(s), Some(theme)) = (self.surface.as_ref(), shared(|s| s.theme)) else {
            return;
        };
        let open = crate::folders::open_pin();
        let hover = self.hover.and_then(|h| {
            if matches!(h, Hit::Pin(i) if open == Some(i)) {
                return None; // drawn as open
            }
            Some(Mark {
                key: spot(h),
                rect: self.drawn_rect(h)?,
                radius: 6.0,
                color: if self.pressed == Some(h) {
                    theme.pressed
                } else {
                    theme.hover
                },
            })
        });
        s.highlight(hover, self.scale());
        let pulses = self.starting(theme.text.with_alpha(0.16));
        s.pulse(&pulses, self.scale());
    }

    /// The pins of apps that are starting and have no new window yet.
    fn starting(&self, color: crate::render::Rgba) -> Vec<Mark> {
        STARTING.with(|l| {
            let mut l = l.borrow_mut();
            if l.is_empty() {
                return Vec::new();
            }
            let mut marks = Vec::new();
            l.retain(|a| {
                let Some(i) = pin_with(&a.target) else {
                    return false; // unpinned
                };
                let windows = self.layout.pin_windows.get(i).map_or(0, Vec::len);
                if a.over() || windows > a.windows_on(self.hwnd) {
                    START_ENDED.with(|c| c.set(true));
                    return false;
                }
                if let Some(rect) = self.drawn_rect(Hit::Pin(i)) {
                    marks.push(Mark {
                        key: spot(Hit::Pin(i)),
                        rect,
                        radius: 6.0,
                        color,
                    });
                }
                true
            });
            marks
        })
    }

    /// Draws the bar and shows it. When only press state changed (same
    /// content, same layout), tells the compositor that only those buttons
    /// changed, so it doesn't recompose the whole bar.
    fn render_and_present(&mut self) -> bool {
        let light = self.model.is_some();
        let was_gliding = self.gliding;
        let before = light.then(|| self.layout.clone());
        if let Some(s) = self.surface.as_ref() {
            s.defer_present(true);
        }
        let ok = self.render();
        let Some(s) = self.surface.as_ref() else {
            return ok;
        };
        s.defer_present(false);
        if !ok {
            return false;
        }
        let now = (
            self.press.map(|(h, _)| h),
            self.drag.is_some_and(|d| d.active),
            crate::folders::open_pin(),
        );
        let was = std::mem::replace(&mut self.painted, now);
        let all = std::mem::take(&mut self.all_changed) || was_gliding || self.gliding;
        if self.gliding || self.pressing() {
            anim::next_frame(self.hwnd);
        }
        if std::mem::take(&mut self.move_pending) {
            self.move_window();
        }
        if std::mem::take(&mut self.clip_pending) {
            self.clip_window();
        }
        let dirty = match before {
            Some(old) if !all && old == self.layout && !now.1 && !was.1 && now.2 == was.2 => {
                [was.0, now.0]
                    .into_iter()
                    .flatten()
                    .filter_map(|h| self.hit_rect(h))
                    .reduce(|a, b| {
                        let (l, t) = (a.x.min(b.x), a.y.min(b.y));
                        let (r, bt) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
                        RectF::new(l, t, r - l, bt - t)
                    })
            }
            _ => None,
        };
        let sc = self.scale();
        let px = dirty.map(|r| RECT {
            left: ((r.x - 2.0) * sc).floor() as i32,
            top: ((r.y - 2.0) * sc).floor() as i32,
            right: ((r.x + r.w + 2.0) * sc).ceil() as i32,
            bottom: ((r.y + r.h + 2.0) * sc).ceil() as i32,
        });
        self.show_marks();
        s.present(px)
    }

    /// Where the last frame had a button: on its way to `hit_rect` while it
    /// glides there.
    fn drawn_rect(&self, hit: Hit) -> Option<RectF> {
        let mut r = self.hit_rect(hit)?;
        let key = match hit {
            Hit::Pin(i) => shared(|s| s.pins.get(i).map(pin_spot)).flatten(),
            // The player's buttons move with it.
            Hit::MediaPlay | Hit::MediaMore => Some(spot(Hit::MediaInfo)),
            _ => Some(spot(hit)),
        };
        r.x += key.map_or(0.0, |k| self.glide.drift(k));
        Some(r)
    }

    /// Where a button belongs, in DIPs inside the bar.
    fn hit_rect(&self, hit: Hit) -> Option<RectF> {
        match hit {
            Hit::Tray(id) => self
                .layout
                .tray
                .iter()
                .find(|(_, i)| *i == id)
                .map(|(r, _)| *r),
            Hit::Overflow => self.layout.overflow,
            Hit::Bell => Some(self.layout.bell),
            Hit::Volume => self.layout.volume,
            Hit::Clock => Some(self.layout.clock),
            Hit::Beckon => Some(self.layout.beckon),
            Hit::TaskMore => self.layout.task_more,
            Hit::MediaInfo => self.layout.player.map(|l| l.info),
            Hit::MediaPlay => self.layout.player.map(|l| l.play),
            Hit::MediaMore => self.layout.player.and_then(|l| l.more),
            Hit::Perf => self.layout.perf,
            Hit::Battery(i) => self.layout.batteries.get(i).copied(),
            Hit::Privacy => self.layout.privacy,
            Hit::Settings => self.layout.settings.map(|(r, _)| r),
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
    }

    /// Screen point on the bar's inner edge, centered on `hit`; popups open from here.
    fn anchor_for(&self, hit: Hit) -> POINT {
        let r = self.hit_rect(hit).unwrap_or_default();
        let s = self.scale();
        let y = if self.edge == Edge::Bottom {
            self.full_rect.top
        } else {
            self.full_rect.bottom
        };
        POINT {
            x: self.rect.left + ((r.x + r.w / 2.0) * s) as i32,
            y,
        }
    }

    fn on_monitor(&self, pt: POINT) -> bool {
        let m = self.monitor.rect;
        pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
    }
}

/// While something holds the bar on `monitor` open: when to look at it again,
/// and how much longer than that it stays, in milliseconds.
fn holding(monitor: HMONITOR) -> Option<(u32, u32)> {
    if held_by_panel(monitor) {
        return Some((POLL_HELD_MS, HELD_MORE_MS));
    }
    // It goes by itself soon after the pointer left.
    (crate::preview::is_visible() && is_on(crate::preview::window(), monitor))
        .then_some((POLL_FAST_MS, 0))
}

/// Every bar for a problem report: whether it is up, why, and what holds it.
pub fn explain() -> String {
    use std::fmt::Write;
    BARS.with(|b| {
        let Ok(bars) = b.try_borrow() else {
            return "busy\n".into();
        };
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let mut s = String::new();
        for b in bars.iter() {
            let m = b.monitor.handle;
            let auto = shared(|s| b.auto_hides(&s.cfg)).unwrap_or(false);
            let state = if b.away {
                "stays away"
            } else if b.animating {
                "is moving"
            } else if b.show_target <= 0.0 {
                "is hidden"
            } else {
                "is up"
            };
            let r = b.full_rect;
            let _ = writeln!(
                s,
                "Bar {}: {:?}, {:?} edge, hides by itself: {auto}. It {state} (last change: {}). {}x{} at {},{}, window visible: {}",
                b.monitor.number,
                b.mode,
                b.edge,
                b.because,
                r.right - r.left,
                r.bottom - r.top,
                r.left,
                r.top,
                unsafe { IsWindowVisible(b.hwnd) }.as_bool(),
            );
            let bottom = b.edge == Edge::Bottom;
            let holds: Vec<&str> = [
                (keeps_up(b.full_rect, b.monitor.rect, bottom, pt), "the pointer"),
                (crate::settings::keeps_bar(), "Settings"),
                (panel_on(m), "a Beckon panel"),
                (native_menu_on(m), "a Windows menu"),
                (
                    crate::preview::is_visible() && is_on(crate::preview::window(), m),
                    "a preview",
                ),
                (b.forced, "a menu over a full-screen app"),
                (b.pressed.is_some() || b.drag.is_some(), "a click or drag"),
            ]
            .into_iter()
            .filter_map(|(is, what)| is.then_some(what))
            .collect();
            let _ = writeln!(
                s,
                "  held up by: {}; full-screen app has the focus: {}, is in front: {}",
                match holds.is_empty() {
                    true => "nothing".into(),
                    false => holds.join(", "),
                },
                crate::gamemode::active_on(m),
                crate::gamemode::shown_on(m),
            );
        }
        s
    })
}

/// `holding`, not counting a preview, which only follows the pointer. Settings
/// keep the bars up on every monitor, to show what a change does.
fn held_by_panel(monitor: HMONITOR) -> bool {
    crate::settings::keeps_bar() || menu_on(monitor)
}

/// A menu is open on `monitor`, Beckon's or another app's (a tray icon's).
fn menu_on(monitor: HMONITOR) -> bool {
    panel_on(monitor) || native_menu_on(monitor)
}

/// A plain Windows menu is open on `monitor`, whichever app it belongs to.
fn native_menu_on(monitor: HMONITOR) -> bool {
    unsafe {
        FindWindowW(w!("#32768"), None)
            .is_ok_and(|h| IsWindowVisible(h).as_bool() && is_on(Some(h), monitor))
    }
}

/// One of Beckon's menus or panels is open on `monitor`.
fn panel_on(monitor: HMONITOR) -> bool {
    (crate::trayui::flyout_open() && is_on(crate::trayui::flyout_window(), monitor))
        || (crate::notes::is_open() && is_on(crate::notes::window(), monitor))
        || (crate::menu::is_visible() && is_on(crate::menu::window(), monitor))
        || (crate::start::is_visible() && is_on(crate::start::window(), monitor))
        || (crate::folders::is_open() && is_on(crate::folders::window(), monitor))
        || (crate::popup::is_open() && is_on(crate::popup::window(), monitor))
        || (crate::mixer::is_open() && is_on(crate::mixer::window(), monitor))
        || STEP
            .with(|c| c.get())
            .is_some_and(|(_, bar)| is_on(Some(util::isize_to_hwnd(bar)), monitor))
}

/// Whether an open window is on `monitor`. One that is just opening or closing
/// (None) may be.
fn is_on(window: Option<HWND>, monitor: HMONITOR) -> bool {
    window.is_none_or(|h| unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) } == monitor)
}

fn post_action(action: Action) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    post_action_at(action, p);
}

/// A bar click, captured by [`Bar::click_plan`] and carried out by [`run_click`].
#[derive(Debug, Clone)]
struct ClickPlan {
    hit: Hit,
    /// The windows behind a task or pin button.
    windows: Vec<isize>,
    /// Where popups opened by the click come from.
    anchor: POINT,
    /// The bar is at the bottom: popups open above it.
    above: bool,
    /// The media the bar's player showed when it was clicked.
    media: Option<u64>,
}

/// Carries out a click. Must run with no borrow of the bar list held (see
/// [`Bar::click_plan`]).
fn run_click(plan: ClickPlan) {
    let ClickPlan {
        hit,
        windows,
        anchor,
        above,
        media,
    } = plan;
    match hit {
        Hit::Task(_) | Hit::Settings => crate::appgroup::click(&windows),
        Hit::Beckon => post_action_at(Action::Start, anchor),
        Hit::Pin(i) => {
            let Some((pin, theme)) =
                shared(|s| s.pins.get(i).cloned().map(|p| (p, s.theme))).flatten()
            else {
                return;
            };
            crate::trayui::hide_tip();
            if !windows.is_empty() {
                crate::preview::hide();
                crate::appgroup::click(&windows);
            } else if pin.is_folder() {
                crate::folders::toggle(i, &pin, anchor, above, theme);
            } else {
                crate::pins::launch(&pin);
            }
        }
        Hit::TaskMore | Hit::Desktops => {} // menus opened by the caller
        Hit::MediaPlay => {
            if let Some(id) = media {
                crate::media::command_to(id, crate::media::Cmd::PlayPause);
            }
        }
        Hit::MediaMore => post_action_at(Action::Menu(MenuSection::QuickSettings), anchor),
        Hit::Perf => crate::apps::open("taskmgr.exe"),
        Hit::Battery(i) => {
            let on_bar = shared(|s| crate::battery::for_bar(&s.cfg).0).unwrap_or_default();
            if let Some(b) = on_bar.get(i) {
                b.open_settings();
            }
        }
        Hit::Privacy => {
            if crate::privacy::current().mic.is_empty() {
                crate::apps::open("ms-settings:privacy-webcam");
            } else {
                let muted = crate::audio::mic_muted() == Some(true);
                crate::audio::set_mic_muted(!muted);
                repaint_all();
            }
        }
        Hit::MediaInfo => {
            if let Some(id) = media {
                crate::media::open(id);
            }
        }
        Hit::Tray(id) => {
            crate::trayui::hide_tip();
            crate::tray::click(id, crate::tray::Click::Left, anchor);
        }
        Hit::Overflow => {
            if let Some(theme) = shared(|s| s.theme) {
                crate::trayui::toggle_flyout(anchor, above, theme);
            }
        }
        Hit::Volume => {
            if let Some(theme) = shared(|s| s.theme) {
                crate::trayui::hide_tip();
                crate::mixer::toggle(anchor, above, theme, MIXER_ALL.with(|c| c.get()));
            }
        }
        // Windows' own notification center and calendar don't open while its
        // taskbar is hidden, so the clock opens Beckon's panel like the bell.
        Hit::Clock | Hit::Bell => {
            if let Some((theme, main)) = shared(|s| (s.theme, s.main)) {
                crate::notes::toggle(anchor, above, theme, main);
            }
        }
    }
}

fn post_action_at(action: Action, p: POINT) {
    let main = shared(|s| s.main).unwrap_or_default();
    crate::app::post_action(main, action, p);
}

/// Paints the bar, or, while its window is hidden (auto-hidden, or out of the
/// way of a full-screen app or game), only notes that it needs a paint; the
/// paint happens when the window shows again.
/// Repaints after something the bar shows may have changed.
fn paint(hwnd: HWND) {
    with_bar(hwnd, |b| b.model = None);
    paint_light(hwnd);
}

/// After only the hovered or pressed button changed.
fn touched(hwnd: HWND) {
    let press = with_bar(hwnd, |b| {
        b.show_marks();
        b.pressed.is_some() || b.press.is_some()
    });
    if press == Some(true) {
        paint_light(hwnd);
    }
}

/// An app was opened from a pin with this target: its button on the bars
/// pulses until it has a new window, or for a few seconds.
pub fn starting(target: &str) {
    if !anim::enabled() || !has_windows(target) {
        return;
    }
    let Some(i) = pin_with(target) else { return };
    BARS.with(|b| {
        let Ok(bars) = b.try_borrow() else { return };
        let windows = bars
            .iter()
            .map(|b| {
                let n = b.layout.pin_windows.get(i).map_or(0, Vec::len);
                (b.hwnd.0 as isize, n)
            })
            .collect();
        STARTING.with(|l| {
            let mut l = l.borrow_mut();
            l.retain(|a| a.target != target);
            l.push(Starting {
                target: target.to_string(),
                since: std::time::Instant::now(),
                windows,
            });
        });
        for b in bars.iter() {
            b.show_marks();
        }
    });
}

/// The place on the bars of the pin with this target.
fn pin_with(target: &str) -> Option<usize> {
    shared(|s| s.pins.iter().position(|p| p.target == target)).flatten()
}

/// An app that was opened and has no new window yet.
struct Starting {
    target: String,
    since: std::time::Instant,
    /// How many windows it had on each bar (by window) before.
    windows: Vec<(isize, usize)>,
}

impl Starting {
    /// It took too long, or opened no window: leave it be.
    fn over(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(5)
    }

    fn windows_on(&self, bar: HWND) -> usize {
        let bar = bar.0 as isize;
        self.windows
            .iter()
            .find(|(h, _)| *h == bar)
            .map_or(0, |(_, n)| *n)
    }
}

/// Whether opening `target` should bring up a window its pin can recognize:
/// apps do, web addresses, folders and documents open in something else.
fn has_windows(target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    t.starts_with("shell:appsfolder")
        || [".exe", ".lnk", ".appref-ms"]
            .iter()
            .any(|e| t.ends_with(e))
}

/// Repaints after only press or drag state changed: reuses the model.
fn paint_light(hwnd: HWND) {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        with_bar(hwnd, |b| {
            b.stale = true;
            // What changes meanwhile is in place when the bar comes up.
            b.glide.clear();
        });
        return;
    }
    paint_now(hwnd);
}

fn paint_now(hwnd: HWND) {
    let _probe = crate::stats::probe("bar paint");
    let ok = with_bar(hwnd, |b| b.render_and_present()).unwrap_or(true);
    if START_ENDED.with(|c| c.take()) {
        // Its window came up on this bar: the other bars stop waiting too.
        BARS.with(|b| {
            if let Ok(bars) = b.try_borrow() {
                bars.iter().for_each(Bar::show_marks);
            }
        });
    }
    if !ok {
        // Device lost (driver update, GPU reset): rebuild everything from scratch.
        crate::render::reset_gfx();
        let main = shared(|s| s.main).unwrap_or_default();
        unsafe {
            let _ = PostMessageW(Some(main), WM_BECKON_REBUILD, WPARAM(0), LPARAM(0));
        }
    }
}

/// Whether the window is one of the bars.
pub fn is_bar(hwnd: HWND) -> bool {
    util::class_name(hwnd) == CLASS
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
    let (x, y) = crate::util::lparam_xy(lparam);
    with_bar(hwnd, |b| b.on_bar(x, y))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // Windows reports a move when the bar slides under a resting pointer:
        // no hover, tip or preview for a bar that is on its way out.
        WM_MOUSEMOVE if with_bar(hwnd, |b| b.typed_away || b.show_target <= 0.0) == Some(true) => {
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let dragging = with_bar(hwnd, |b| {
                    let mut d = b.drag?;
                    if !d.active {
                        let (sx, sy) = d.start;
                        if (x - sx).abs() < DRAG_START && (y - sy).abs() < DRAG_START {
                            return None;
                        }
                        d.active = true;
                        b.pressed = None;
                    }
                    let (at, line) = b.drop_at(d.item, x, y);
                    d.at = at;
                    d.line_x = line;
                    b.drag = Some(d);
                    let anchor = b.anchor_for(match d.item {
                        DragItem::Pin(i) => Hit::Pin(i),
                        DragItem::Task(h) => Hit::Task(h),
                        DragItem::Tray(id) => Hit::Tray(id),
                    });
                    Some((at, anchor, b.edge == Edge::Bottom))
                })
                .flatten();
                if let Some((at, anchor, above)) = dragging {
                    crate::preview::hide();
                    match (at, shared(|s| s.theme)) {
                        (DropAt::Unpin, Some(theme)) => {
                            crate::trayui::show_tip("Release to unpin", anchor, above, theme)
                        }
                        (DropAt::Group(_), Some(theme)) => {
                            crate::trayui::show_tip("Add to this group", anchor, above, theme)
                        }
                        (DropAt::Merge(_), Some(theme)) => {
                            crate::trayui::show_tip("Make a group", anchor, above, theme)
                        }
                        (DropAt::Monitor(_), Some(theme)) => {
                            crate::trayui::show_tip("Move to this monitor", anchor, above, theme)
                        }
                        (DropAt::HideTray, Some(theme)) => {
                            crate::trayui::show_tip("Move to hidden icons", anchor, above, theme)
                        }
                        _ => crate::trayui::hide_tip(),
                    }
                    paint_light(hwnd);
                    return LRESULT(0);
                }
                let changed = with_bar(hwnd, |b| {
                    if !b.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        b.tracking = TrackMouseEvent(&mut tme).is_ok();
                        // The pointer just came onto the bar, often to minimize
                        // or switch away from the focused window: refresh its
                        // picture while it is still on screen.
                        crate::snapshot::request(GetForegroundWindow());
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
                    let on_task = matches!(tip, Some((Hit::Task(_) | Hit::Settings, ..)))
                        || matches!(tip, Some((Hit::Pin(i), ..))
                            if with_bar(hwnd, |b| !b.windows_of(Hit::Pin(i)).is_empty()).unwrap_or(false));
                    match tip {
                        Some((hit @ (Hit::Task(_) | Hit::Settings), anchor, above, _))
                            if previews =>
                        {
                            crate::trayui::hide_tip();
                            let wins = with_bar(hwnd, |b| b.windows_of(hit)).unwrap_or_default();
                            if let Some(theme) = shared(|s| s.theme) {
                                crate::preview::hover(wins, anchor, above, theme);
                            }
                        }
                        Some((Hit::Pin(i), anchor, above, _))
                            if previews
                                && with_bar(hwnd, |b| !b.windows_of(Hit::Pin(i)).is_empty())
                                    .unwrap_or(false) =>
                        {
                            crate::trayui::hide_tip();
                            let wins =
                                with_bar(hwnd, |b| b.windows_of(Hit::Pin(i))).unwrap_or_default();
                            if let Some(theme) = shared(|s| s.theme) {
                                crate::preview::hover(wins, anchor, above, theme);
                            }
                        }
                        Some((Hit::Tray(id), anchor, above, _)) => {
                            crate::tray::click(id, crate::tray::Click::Hover, anchor);
                            match (crate::tray::tip(id), shared(|s| s.theme)) {
                                (Some(t), Some(theme)) => {
                                    crate::trayui::name_tip(&t, anchor, above, theme)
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
                                crate::trayui::name_tip(&text, anchor, above, theme);
                            }
                        }
                        Some((_, anchor, above, Some(text))) => {
                            if let Some(theme) = shared(|s| s.theme) {
                                crate::trayui::name_tip(&text, anchor, above, theme);
                            }
                        }
                        _ if changed => crate::trayui::hide_tip(),
                        _ => {}
                    }
                    if changed && !on_task {
                        crate::preview::leave();
                    }
                    crate::preview::pointer_moved();
                    if changed {
                        touched(hwnd);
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
            touched(hwnd);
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
                paint_light(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            crate::trayui::hide_tip();
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let capture = with_bar(hwnd, |b| {
                    b.pressed = b.hit(x, y);
                    let item = match b.pressed {
                        Some(Hit::Pin(i)) => Some(DragItem::Pin(i)),
                        Some(Hit::Task(h)) => Some(DragItem::Task(h)),
                        Some(Hit::Tray(id)) if crate::tray::can_move(id) => {
                            Some(DragItem::Tray(id))
                        }
                        _ => None,
                    };
                    b.drag = item.map(|item| Drag {
                        item,
                        start: (x, y),
                        active: false,
                        at: DropAt::Nowhere,
                        line_x: None,
                    });
                    b.drag.is_some()
                });
                if capture == Some(true) {
                    windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
                }
                paint_light(hwnd);
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            // Capture lost mid-drag (Esc, another window): cancel the drag.
            let had = with_bar(hwnd, |b| b.drag.take().is_some_and(|d| d.active));
            if had == Some(true) {
                crate::trayui::hide_tip();
                paint_light(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let drag = with_bar(hwnd, |b| b.drag.take()).flatten();
            if drag.is_some() {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            }
            if let Some(d) = drag.filter(|d| d.active) {
                crate::trayui::hide_tip();
                finish_drag(d);
                with_bar(hwnd, |b| b.pressed = None);
                repaint_all();
                return LRESULT(0);
            }
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                let clicked = with_bar(hwnd, |b| {
                    let hit = b.hit(x, y);
                    let pressed = b.pressed.take();
                    let hit = hit.filter(|h| Some(*h) == pressed);
                    (
                        hit.map(|h| b.click_plan(h)),
                        (hit == Some(Hit::TaskMore)).then(|| b.layout.task_hidden.clone()),
                        hit == Some(Hit::Desktops),
                    )
                });
                if let Some((plan, more, desks)) = clicked {
                    // Outside the bar borrow: see `Bar::click_plan`.
                    if let Some(plan) = plan {
                        let task = matches!(plan.hit, Hit::Task(_) | Hit::Settings);
                        run_click(plan);
                        if task {
                            crate::preview::hide();
                        }
                    }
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
            let mut pt = crate::util::lparam_point(lparam);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let on = with_bar(hwnd, |b| {
                let (x, y) = b.on_bar(pt.x as f32, pt.y as f32);
                b.hit(x, y)
            })
            .flatten();
            match on {
                Some(Hit::Desktops) => match crate::util::wheel_steps(wparam, 1.0) {
                    0 => {}
                    n => crate::vdesk::step(-n.signum()),
                },
                Some(Hit::Task(h)) if alt_down() => {
                    app_volume(hwnd, h, Some(crate::util::wheel_steps(wparam, 2.0)))
                }
                Some(Hit::Volume) => {
                    crate::audio::nudge_master(crate::util::wheel_steps(wparam, 2.0));
                    repaint_all();
                    if let Some((v, m)) = crate::audio::master() {
                        let tip = if m {
                            "Muted".to_string()
                        } else {
                            format!("Volume {v}%")
                        };
                        if let (Some(theme), Some(anchor)) = (
                            shared(|s| s.theme),
                            with_bar(hwnd, |b| {
                                (b.anchor_for(Hit::Volume), b.edge == Edge::Bottom)
                            }),
                        ) {
                            crate::trayui::show_tip(&tip, anchor.0, anchor.1, theme);
                        }
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            // Middle click opens another window of an app, or the menu on empty
            // bar space.
            if let Some((x, y)) = dip_point(hwnd, lparam) {
                match with_bar(hwnd, |b| b.hit(x, y)) {
                    Some(Some(Hit::Task(h))) if alt_down() => app_volume(hwnd, h, None),
                    // Middle click: another window of that app.
                    Some(Some(Hit::Task(h))) => crate::appgroup::new_window(util::isize_to_hwnd(h)),
                    Some(Some(Hit::Pin(i))) => {
                        if let Some(pin) = shared(|s| s.pins.get(i).cloned()).flatten() {
                            if !pin.is_folder() {
                                crate::pins::launch(&pin);
                            }
                        }
                    }
                    Some(Some(Hit::Volume)) => {
                        crate::audio::toggle_master_mute();
                        repaint_all();
                    }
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
                        let group =
                            with_bar(hwnd, |b| b.windows_of(Hit::Task(h))).unwrap_or_default();
                        task_menu(hwnd, util::isize_to_hwnd(h), group)
                    }
                    Some((Some(Hit::Settings), _)) => {
                        crate::trayui::hide_tip();
                        crate::preview::hide();
                        let open = with_bar(hwnd, |b| b.windows_of(Hit::Settings));
                        if let Some(h) = open.and_then(|w| w.first().copied()) {
                            task_menu(hwnd, h, vec![h]);
                        }
                    }
                    Some((Some(Hit::Desktops), _)) => desktops_menu(hwnd),
                    Some((Some(Hit::Volume), _)) => {
                        crate::trayui::hide_tip();
                        volume_menu(hwnd);
                    }
                    Some((Some(Hit::Beckon), _)) => beckon_menu(hwnd),
                    Some((Some(Hit::Pin(i)), _)) => {
                        crate::trayui::hide_tip();
                        crate::preview::hide();
                        let running =
                            with_bar(hwnd, |b| b.windows_of(Hit::Pin(i))).unwrap_or_default();
                        pin_menu(hwnd, i, running);
                    }
                    Some((Some(Hit::Tray(id)), Some(anchor))) => {
                        crate::trayui::hide_tip();
                        crate::tray::click(id, crate::tray::Click::Right, anchor);
                    }
                    // The rest of the bar has no menu of its own.
                    Some(_) => {
                        crate::trayui::hide_tip();
                        crate::preview::hide();
                        beckon_menu(hwnd);
                    }
                    None => {}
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
            let on = with_bar(hwnd, |b| {
                let (x, y) = b.on_bar(pt.x as f32, pt.y as f32);
                b.hit(x, y)
            })
            .flatten();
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
            } else if on == Some(Hit::Beckon) {
                let added = crate::pins::pin_paths_to_start(&paths);
                tracing::info!(added, "files dropped on the Beckon button pinned to Start");
            } else {
                // Anywhere else on the bar: pin them to the bar where they were dropped.
                let slot = with_bar(hwnd, |b| {
                    b.layout
                        .pins
                        .iter()
                        .filter(|(r, _)| r.x + r.w / 2.0 < pt.x as f32 / s)
                        .count()
                })
                .unwrap_or(usize::MAX);
                let mut pins = crate::pins::Pins::load();
                let mut at = slot.min(pins.bar.len());
                for path in &paths {
                    let pin = crate::pins::for_path(path);
                    if pins.is_bar_pinned(&pin.target) {
                        continue;
                    }
                    pins.bar.insert(at, pin);
                    at += 1;
                }
                pins.save();
                reload_pins();
                tracing::info!(
                    n = paths.len(),
                    "files dropped on the bar pinned to the bar"
                );
            }
            LRESULT(0)
        }
        WM_BAR_SLIDE => {
            let _probe = crate::stats::probe("bar slide");
            // Shown again: bring it up to date before it comes into view.
            if with_bar(hwnd, |b| std::mem::take(&mut b.stale)) == Some(true) {
                paint(hwnd);
            }
            if with_bar(hwnd, |b| b.run_slide()).is_none() {
                // The bar list is busy: try again in a moment.
                SetTimer(Some(hwnd), TIMER_ANIM, 15, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            with_bar(hwnd, |b| {
                // Still to start (see WM_BAR_SLIDE), or turned around since.
                if b.slide.is_none_or(|r| r.now() != b.show_target) {
                    b.run_slide();
                } else {
                    b.end_slide();
                }
            });
            LRESULT(0)
        }
        anim::WM_FRAME => {
            let _probe = crate::stats::probe("bar glide");
            if with_bar(hwnd, |b| b.all_changed |= b.gliding).is_some() {
                paint_light(hwnd);
            } else {
                anim::next_frame(hwnd); // the bar list is busy
            }
            LRESULT(0)
        }
        WM_BAR_WAKE => {
            woken(hwnd, wparam.0, crate::app::unpack_point(lparam));
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_POLL => {
            check(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PERF => {
            let _probe = crate::stats::probe("bar perf widget");
            // Not for a hidden bar: the sampling rests while no bar asks.
            if shared(|s| s.cfg.perf_widget).unwrap_or(false) && IsWindowVisible(hwnd).as_bool() {
                let text = crate::perf::label(&crate::perf::sample());
                let changed = with_bar(hwnd, |b| {
                    let changed = b.perf_text != text;
                    b.perf_text = text;
                    b.all_changed |= changed;
                    changed
                })
                .unwrap_or(true);
                if changed {
                    paint_light(hwnd);
                }
            }
            LRESULT(0)
        }
        // The clock was set, the time zone changed, or the PC woke up: the
        // minute timer would show the old time for up to a minute.
        WM_TIMECHANGE => {
            with_bar(hwnd, |b| b.update_clock());
            paint(hwnd);
            LRESULT(0)
        }
        WM_POWERBROADCAST
            if matches!(
                wparam.0 as u32,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND
            ) =>
        {
            with_bar(hwnd, |b| b.update_clock());
            paint(hwnd);
            LRESULT(1)
        }
        WM_TIMER if wparam.0 == TIMER_CLOCK => {
            let _probe = crate::stats::probe("bar clock");
            with_bar(hwnd, |b| b.update_clock());
            paint(hwnd);
            LRESULT(0)
        }
        WM_BAR_APPBAR => {
            match wparam.0 as u32 {
                ABN_POSCHANGED => {
                    let cfg = shared(|s| s.cfg.clone());
                    if let Some(cfg) = cfg {
                        with_bar(hwnd, |b| {
                            b.read_work_area();
                            b.place(&cfg)
                        });
                        paint(hwnd);
                    }
                }
                ABN_FULLSCREENAPP => {
                    crate::trail::note(format!(
                        "Windows says: a full-screen app is open={}",
                        lparam.0 != 0
                    ));
                    // Only a hint to look now: it doesn't say which monitor,
                    // and the app may not be done changing.
                    crate::gamemode::invalidate();
                    check(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE if wparam.0 == SPI_SETWORKAREA.0 as usize => {
            // Often sent from inside a bar update, so not here and now.
            let _ = PostMessageW(Some(hwnd), WM_BAR_WORK_AREA, WPARAM(0), LPARAM(0));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_BAR_WORK_AREA => {
            // Docked bars reserve their own space, and hear of others by
            // ABN_POSCHANGED. The rest stand in the area that is left.
            if let Some(cfg) = shared(|s| s.cfg.clone()) {
                let moved = with_bar(hwnd, |b| {
                    let moved = b.mode != BarMode::Docked && b.read_work_area();
                    if moved {
                        b.place(&cfg);
                    }
                    moved
                });
                if moved == Some(true) {
                    paint(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Geometry changed: let the main loop rebuild all bars.
            let main = shared(|s| s.main).unwrap_or_default();
            let _ = PostMessageW(Some(main), WM_BECKON_REBUILD, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_WINDOWPOSCHANGED => {
            let pos = &*(lparam.0 as *const WINDOWPOS);
            if pos.flags.contains(SWP_SHOWWINDOW) {
                // Shown again (often from inside a bar update, so not here and now).
                let _ = PostMessageW(Some(hwnd), WM_BAR_SHOWN, WPARAM(0), LPARAM(0));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_BAR_SHOWN => {
            if shared(|s| s.cfg.perf_widget).unwrap_or(false) {
                crate::perf::sample(); // fresh numbers by the next look
            }
            if with_bar(hwnd, |b| std::mem::take(&mut b.stale)) == Some(true) {
                paint(hwnd);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Menu items listing an app's windows (when it has several), ids from `base`.
fn window_items(group: &[HWND], base: usize) -> Vec<crate::popup::Item> {
    use crate::popup::{Image, Item};
    if group.len() < 2 {
        return Vec::new();
    }
    let active = crate::winlist::active();
    let mut items: Vec<Item> = group
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let title = crate::util::window_text(*h);
            Item::new(base + i, if title.is_empty() { "Window" } else { &title })
                .image(Image::Window(h.0 as isize))
                .checked(active == Some(*h))
        })
        .collect();
    items.push(Item::sep());
    items
}

/// Right-click menu for a task button.
fn task_menu(bar: HWND, target: HWND, group: Vec<HWND>) {
    app_menu(target, group, |items| run_popup(bar, items));
}

/// The same menu for one window, at the pointer (on its preview, or its row in
/// the cursor menu). The bar stays up meanwhile.
pub fn window_menu(target: HWND, theme: Theme) {
    app_menu(target, vec![target], |items| crate::menu::ask(items, theme));
}

fn app_menu(
    target: HWND,
    group: Vec<HWND>,
    ask: impl FnOnce(Vec<crate::popup::Item>) -> Option<usize>,
) {
    use crate::popup::{icons, Image, Item};
    const CMD_MIN: usize = 1;
    const CMD_MAX: usize = 2;
    const CMD_MOVE: usize = 3;
    const CMD_CLOSE: usize = 4;
    const CMD_PIN: usize = 5;
    const CMD_NEW: usize = 6;
    const CMD_PIN_BAR: usize = 7;
    const CMD_CLOSE_ALL: usize = 8;
    const CMD_TOPMOST: usize = 9;
    const CMD_ALL_DESKS: usize = 10;
    const CMD_QUIET: usize = 11;
    const CMD_OPACITY: usize = 20;
    const CMD_DESK: usize = 100;
    const CMD_WIN: usize = 200;
    const CMD_TASK: usize = 300;
    const CMD_RECENT: usize = 400;
    const OPACITIES: [u8; 4] = [100, 90, 75, 50];
    // Beckon's settings are not an app to start again, pin or keep quiet.
    let own = crate::settings::icon_color(target).is_some();
    let exe = crate::icons::exe_path(target).filter(|_| !own);
    let pins = crate::pins::Pins::load();
    let pin = crate::appgroup::pin_of(target).filter(|_| !own);
    // A Store app may also be pinned by its program (older pins).
    let targets = [pin.as_ref().map(|p| p.target.as_str()), exe.as_deref()];
    let mut targets = targets.iter().flatten();
    let start_pinned = targets.clone().any(|t| pins.is_start_pinned(t));
    let bar_pinned = targets.any(|t| pins.is_bar_pinned(t));
    // The app's other windows, for "Close all windows".
    let siblings: Vec<HWND> = if group.len() > 1 {
        group.clone()
    } else {
        crate::winlist::windows()
            .into_iter()
            .map(|w| w.hwnd)
            .filter(|h| *h == target || crate::appgroup::same_app(*h, target))
            .collect()
    };
    let (minimized, maximized) =
        unsafe { (IsIconic(target).as_bool(), IsZoomed(target).as_bool()) };
    // It may be minimized from here.
    crate::snapshot::request(target);
    let probe = crate::stats::probe("read window menu");
    let mut items = Vec::new();
    if let Some(e) = &exe {
        let name = crate::pins::app_name(e);
        items.push(Item::header(CMD_NEW, &name).image(Image::Window(target.0 as isize)));
        items.push(Item::sep());
    }
    // The app's jump list: its tasks, then recent files in a submenu.
    let id = crate::appgroup::of_window(target);
    let jump = crate::jumplist::for_app(&id.aumid, &id.exe);
    if !jump.is_empty() {
        for (i, t) in jump.tasks.iter().enumerate() {
            items.push(Item::new(CMD_TASK + i, &t.title));
        }
        if !jump.recent.is_empty() {
            let sub = jump
                .recent
                .iter()
                .enumerate()
                .map(|(i, r)| Item::new(CMD_RECENT + i, &r.title))
                .collect();
            items.push(Item::sub("Recent", sub).icon(icons::RECENT));
        }
        items.push(Item::sep());
    }
    items.extend(window_items(&group, CMD_WIN));
    items.push(if minimized {
        Item::new(CMD_MIN, "Restore").icon(icons::RESTORE)
    } else {
        Item::new(CMD_MIN, "Minimize").icon(icons::MINIMIZE)
    });
    items.push(if maximized {
        Item::new(CMD_MAX, "Restore down").icon(icons::RESTORE)
    } else {
        Item::new(CMD_MAX, "Maximize").icon(icons::MAXIMIZE)
    });
    if crate::monitors::all().len() > 1 {
        items.push(Item::new(CMD_MOVE, "Move to next monitor").icon(icons::MONITOR));
    }
    let (desks, cur_desk) = crate::vdesk::list();
    if desks.len() > 1 {
        let sub = desks
            .iter()
            .enumerate()
            .map(|(i, d)| Item::new(CMD_DESK + i, &d.name).checked(i == cur_desk))
            .collect();
        items.push(Item::sub("Move to desktop", sub).icon(icons::DESKTOPS));
    }
    // Window extras: always on top, every desktop, see-through.
    let topmost = crate::winlist::is_topmost(target);
    let all_desks = crate::vdesk::on_all_desktops(target);
    let opacity = crate::winlist::opacity(target);
    let mut extras = vec![Item::new(CMD_TOPMOST, "Always on top").checked(topmost)];
    if let Some(on) = all_desks {
        extras.push(Item::new(CMD_ALL_DESKS, "Show on all desktops").checked(on));
    }
    if crate::winlist::can_set_opacity(target) {
        extras.push(Item::sep());
        for (i, p) in OPACITIES.iter().enumerate() {
            let label = if *p == 100 {
                "Not see-through".to_string()
            } else {
                format!("See-through {p}%")
            };
            let near = OPACITIES
                .iter()
                .min_by_key(|q| (**q as i32 - opacity as i32).abs())
                .copied();
            extras.push(Item::new(CMD_OPACITY + i, &label).checked(near == Some(*p)));
        }
    }
    items.push(Item::sub("Window", extras).icon(icons::WINDOW));
    // Efficiency mode for this app while a game is full screen.
    let quiet_key = exe.as_deref().map(crate::quiet::key);
    let quiet_on = quiet_key.as_ref().is_some_and(|k| {
        crate::config::Config::load().is_ok_and(|c| {
            c.general
                .quiet_apps
                .iter()
                .any(|a| crate::quiet::key(a) == *k)
        })
    });
    if quiet_key.as_deref().is_some_and(crate::quiet::allowed) {
        items.push(Item::new(CMD_QUIET, "Quiet while gaming").checked(quiet_on));
    }
    if pin.is_some() && (!bar_pinned || !start_pinned) {
        items.push(Item::sep());
        if !bar_pinned {
            items.push(Item::new(CMD_PIN_BAR, "Pin to the bar").icon(icons::PIN));
        }
        if !start_pinned {
            items.push(Item::new(CMD_PIN, "Pin to Start").icon(icons::PIN));
        }
    }
    items.push(Item::sep());
    if siblings.len() > 1 {
        items.push(
            Item::new(
                CMD_CLOSE_ALL,
                &format!("Close all {} windows", siblings.len()),
            )
            .icon(icons::CLOSE_ALL)
            .danger(),
        );
    }
    items.push(
        Item::new(CMD_CLOSE, "Close window")
            .icon(icons::CLOSE)
            .danger(),
    );
    drop(probe);
    match ask(items) {
        Some(CMD_NEW) => crate::appgroup::new_window(target),
        Some(CMD_MIN) if minimized => crate::winlist::activate(target),
        Some(CMD_MIN) => crate::winlist::minimize(target),
        Some(CMD_MAX) => crate::winlist::toggle_maximize(target),
        Some(CMD_MOVE) => crate::winlist::move_to_next_monitor(target),
        Some(CMD_CLOSE) => crate::winlist::close(target),
        Some(CMD_TOPMOST) => crate::winlist::set_topmost(target, !topmost),
        Some(CMD_QUIET) => {
            if let Some(k) = &quiet_key {
                crate::settings::set_quiet_app(k, !quiet_on);
            }
        }
        Some(CMD_ALL_DESKS) => {
            crate::vdesk::set_on_all_desktops(target, !all_desks.unwrap_or(false))
        }
        Some(n) if (CMD_OPACITY..CMD_OPACITY + OPACITIES.len()).contains(&n) => {
            crate::winlist::set_opacity(target, OPACITIES[n - CMD_OPACITY])
        }
        Some(CMD_CLOSE_ALL) => {
            for h in siblings {
                crate::winlist::close(h);
            }
        }
        Some(CMD_PIN) => {
            if let Some(p) = pin {
                let mut pins = crate::pins::Pins::load();
                if pins.add_start(p) {
                    pins.save();
                }
            }
        }
        Some(CMD_PIN_BAR) => {
            if let Some(p) = pin {
                let mut pins = crate::pins::Pins::load();
                if pins.add_bar(p) {
                    pins.save();
                }
                reload_pins();
            }
        }
        Some(n) if n >= CMD_RECENT => {
            if let Some(r) = jump.recent.get(n - CMD_RECENT) {
                r.open_with(&id.exe);
            }
        }
        Some(n) if n >= CMD_TASK => {
            if let Some(t) = jump.tasks.get(n - CMD_TASK) {
                t.open();
            }
        }
        Some(n) if n >= CMD_WIN => {
            if let Some(h) = group.get(n - CMD_WIN) {
                crate::winlist::activate(*h);
            }
        }
        Some(n) if n >= CMD_DESK => {
            if let Err(e) = crate::vdesk::move_window(target, n - CMD_DESK) {
                crate::install::show_message(&e);
            }
        }
        _ => {}
    }
}

/// Shows a Beckon menu at the pointer for `bar`, keeping the bar up meanwhile.
fn run_popup(bar: HWND, items: Vec<crate::popup::Item>) -> Option<usize> {
    let theme = shared(|s| s.theme)?;
    let (edge_y, above) = with_bar(bar, |b| {
        if b.edge == Edge::Bottom {
            (b.full_rect.top, true)
        } else {
            (b.full_rect.bottom, false)
        }
    })?;
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let picked = crate::popup::show_from_bar(items, theme, pt.x, edge_y, above);
    paint(bar);
    picked
}

/// Lists the windows that did not fit on a centered bar; picking one activates it.
fn task_more_menu(bar: HWND, hidden: &[isize]) {
    use crate::popup::{Image, Item};
    let windows = crate::winlist::windows();
    let mut items = Vec::new();
    for (i, h) in hidden.iter().enumerate() {
        let hwnd = util::isize_to_hwnd(*h);
        let Some(t) = windows.iter().find(|t| t.hwnd == hwnd) else {
            continue;
        };
        let mut title: String = t.title.chars().take(60).collect();
        if title.is_empty() {
            title.clone_from(&t.exe);
        }
        items.push(Item::new(i + 1, &title).image(Image::Window(*h)));
    }
    if let Some(h) = run_popup(bar, items)
        .and_then(|c| c.checked_sub(1))
        .and_then(|i| hidden.get(i))
    {
        crate::winlist::activate(util::isize_to_hwnd(*h));
    }
}

/// Keeps a tray icon on the bar at `slot` (an index into the bar's tray icons
/// as they are drawn now, left to right, which may include the icon itself).
fn keep_tray_icon(id: u64, slot: usize) {
    let (shown, _) = crate::tray::icons();
    let mut order: Vec<u64> = shown.iter().map(|i| i.id).collect();
    let slot = match order.iter().position(|i| *i == id) {
        Some(from) => {
            order.remove(from);
            if slot > from {
                slot - 1
            } else {
                slot
            }
        }
        None => slot,
    };
    order.insert(slot.min(order.len()), id);
    crate::tray::keep_on_bar(id, &order);
}

/// A tray icon dragged out of the ^ flyout is over `pt` (screen pixels), or
/// the drag ended (None). The bar under the pointer shows where it would land.
/// Returns whether releasing here keeps it on the bar.
pub fn tray_drag_over(id: u64, pt: Option<POINT>) -> bool {
    let mut changed: Vec<HWND> = Vec::new();
    let mut ok = false;
    BARS.with(|b| {
        let Ok(mut bars) = b.try_borrow_mut() else {
            return;
        };
        for bar in bars.iter_mut() {
            let at = pt.and_then(|pt| bar.external_tray_at(pt));
            let old = bar.drag;
            bar.drag = match at {
                Some((at @ DropAt::Tray(_), line)) => {
                    ok = true;
                    Some(Drag {
                        item: DragItem::Tray(id),
                        start: (0.0, 0.0),
                        active: true,
                        at,
                        line_x: line,
                    })
                }
                // Only clear this flyout drag, never a drag the bar runs itself.
                _ if old.is_some_and(|d| d.item == DragItem::Tray(id) && !bar.has_capture()) => {
                    None
                }
                _ => old,
            };
            if bar.drag.map(|d| (d.at, d.line_x)) != old.map(|d| (d.at, d.line_x)) {
                changed.push(bar.hwnd);
            }
        }
    });
    for h in changed {
        paint_light(h);
    }
    ok
}

/// A tray icon dragged out of the ^ flyout was released at `pt`. Returns
/// whether it was dropped onto a bar's tray (and is now kept there).
pub fn tray_drop(id: u64, pt: POINT) -> bool {
    let slot = BARS.with(|b| {
        let bars = b.try_borrow().ok()?;
        bars.iter().find_map(|bar| match bar.external_tray_at(pt) {
            Some((DropAt::Tray(slot), _)) => Some(slot),
            _ => None,
        })
    });
    tray_drag_over(id, None);
    match slot {
        Some(slot) => {
            keep_tray_icon(id, slot);
            true
        }
        None => false,
    }
}

impl Bar {
    /// Where a tray icon from the flyout would land at `pt` (screen pixels),
    /// if the pointer is on this bar (or just past its edge) and it shows the tray.
    fn external_tray_at(&self, pt: POINT) -> Option<(DropAt, Option<f32>)> {
        if !self.visible || !self.shows_tray() {
            return None;
        }
        let s = self.scale();
        let slack = (12.0 * s) as i32;
        let r = self.full_rect;
        let inside =
            pt.x >= r.left && pt.x < r.right && pt.y >= r.top - slack && pt.y < r.bottom + slack;
        if !inside {
            return None;
        }
        let x = (pt.x - self.rect.left) as f32 / s;
        Some(self.tray_slot_at(x))
    }

    fn has_capture(&self) -> bool {
        unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetCapture() == self.hwnd }
    }
}

/// Applies a finished drag: reorder, pin, unpin or add to a group.
fn finish_drag(d: Drag) {
    if let DragItem::Tray(id) = d.item {
        match d.at {
            DropAt::Tray(slot) => keep_tray_icon(id, slot),
            DropAt::HideTray => {
                crate::tray::move_to_hidden(id);
                crate::trayui::reopen_flyout();
            }
            _ => {}
        }
        return;
    }
    if let DropAt::Monitor(m) = d.at {
        // Every window the dragged button stands for.
        let wins: Vec<isize> = BARS.with(|b| {
            b.try_borrow()
                .ok()
                .and_then(|bars| {
                    bars.iter().find_map(|bar| match d.item {
                        DragItem::Task(h) => {
                            bar.layout.tasks.iter().any(|(_, t)| *t == h).then(|| {
                                bar.layout
                                    .members
                                    .iter()
                                    .find(|(x, _)| *x == h)
                                    .map_or_else(|| vec![h], |(_, m)| m.clone())
                            })
                        }
                        DragItem::Pin(i) => bar
                            .layout
                            .pin_windows
                            .get(i)
                            .filter(|w| !w.is_empty())
                            .cloned(),
                        DragItem::Tray(_) => None,
                    })
                })
                .unwrap_or_default()
        });
        let to = windows::Win32::Graphics::Gdi::HMONITOR(m as *mut _);
        for h in wins {
            crate::winlist::move_to_monitor(util::isize_to_hwnd(h), to);
        }
        return;
    }
    let mut pins = crate::pins::Pins::load();
    match (d.item, d.at) {
        (DragItem::Pin(i), DropAt::Unpin) => {
            if i < pins.bar.len() {
                let p = pins.bar.remove(i);
                tracing::info!(name = %p.name, "unpinned from the bar by dragging");
            }
        }
        (DragItem::Pin(i), DropAt::Pins(slot)) => {
            if i < pins.bar.len() {
                let p = pins.bar.remove(i);
                let slot = if slot > i { slot - 1 } else { slot };
                pins.bar.insert(slot.min(pins.bar.len()), p);
            }
        }
        (DragItem::Pin(i), DropAt::Group(g)) if i != g => {
            if i < pins.bar.len() && g < pins.bar.len() && pins.bar[g].group {
                let p = pins.bar.remove(i);
                let g = if g > i { g - 1 } else { g };
                // Groups don't nest: a dragged group brings its shortcuts.
                if p.group {
                    pins.bar[g].items.extend(p.items);
                } else {
                    pins.bar[g].items.push(p);
                }
            }
        }
        (DragItem::Pin(i), DropAt::Merge(t)) if i != t => {
            if i < pins.bar.len() && t < pins.bar.len() {
                let p = pins.bar.remove(i);
                let t = if t > i { t - 1 } else { t };
                let first = std::mem::take(&mut pins.bar[t]);
                let (name, moved) = if p.group {
                    (p.name.clone(), p.items)
                } else {
                    ("Group".to_string(), vec![p])
                };
                let mut items = vec![first];
                items.extend(moved);
                pins.bar[t] = crate::pins::Pin {
                    name,
                    target: String::new(),
                    group: true,
                    items,
                };
            }
        }
        (DragItem::Task(h), DropAt::Merge(t)) => {
            if let Some(p) = crate::appgroup::pin_of(util::isize_to_hwnd(h)) {
                if t < pins.bar.len() && pins.bar[t].target != p.target {
                    let first = std::mem::take(&mut pins.bar[t]);
                    pins.bar[t] = crate::pins::Pin {
                        name: "Group".into(),
                        target: String::new(),
                        group: true,
                        items: vec![first, p],
                    };
                }
            }
        }
        (DragItem::Task(h), DropAt::Pins(slot)) => {
            if let Some(pin) = crate::appgroup::pin_of(util::isize_to_hwnd(h)) {
                if !pins.is_bar_pinned(&pin.target) {
                    pins.bar.insert(slot.min(pins.bar.len()), pin);
                }
            }
        }
        (DragItem::Task(h), DropAt::Group(g)) => {
            if let (Some(pin), Some(grp)) = (
                crate::appgroup::pin_of(util::isize_to_hwnd(h)),
                pins.bar.get_mut(g),
            ) {
                if grp.group {
                    grp.items.push(pin);
                }
            }
        }
        (DragItem::Task(h), DropAt::Tasks(slot)) => {
            // Reorder window buttons: rebuild the order from what is shown now.
            let mut order: Vec<isize> = {
                let mut tasks = crate::winlist::windows();
                apply_task_order(&mut tasks);
                tasks.iter().map(|t| t.hwnd.0 as isize).collect()
            };
            if order.contains(&h) {
                // `slot` counts buttons on this bar. Buttons stand for all
                // their app's windows: these move together.
                let buttons = BARS.with(|b| {
                    let bars = b.try_borrow().ok()?;
                    bars.iter().map(Bar::button_windows).find(|buttons| {
                        // Another of the app's windows may stand for it by now.
                        buttons.iter().any(|m| m.contains(&h))
                    })
                });
                let from = |b: &[Vec<isize>]| b.iter().position(|m| m.contains(&h));
                let Some((buttons, from)) = buttons.and_then(|b| from(&b).map(|f| (b, f))) else {
                    return; // closed meanwhile
                };
                move_button(&mut order, &buttons, from, slot);
                TASK_ORDER.with(|o| *o.borrow_mut() = order);
            }
            return;
        }
        _ => return,
    }
    pins.save();
    reload_pins();
}

/// Lists virtual desktops; picking one switches to it.
fn desktops_menu(bar: HWND) {
    use crate::popup::{icons, Item};
    const NEW: usize = 1;
    const BASE: usize = 100;
    let (desks, cur) = crate::vdesk::list();
    let mut items: Vec<Item> = desks
        .iter()
        .enumerate()
        .map(|(i, d)| Item::new(BASE + i, &d.name).checked(i == cur))
        .collect();
    items.push(Item::sep());
    items.push(Item::new(NEW, "New desktop").icon(icons::ADD));
    match run_popup(bar, items) {
        Some(NEW) => crate::vdesk::create(),
        Some(n) if n >= BASE => crate::vdesk::switch_to(n - BASE),
        _ => {}
    }
}

/// Right-click menu for the Beckon button.
/// Right-click menu for the volume icon: mute, default devices, mixers and
/// Windows' sound settings.
fn volume_menu(bar: HWND) {
    use crate::popup::{icons, Item};
    const MUTE: usize = 1;
    const MIC_MUTE: usize = 2;
    const MIXER: usize = 3;
    const LEGACY: usize = 4;
    const SETTINGS: usize = 5;
    const PANEL: usize = 6;
    const RECORDING: usize = 7;
    const OUT: usize = 100;
    const IN: usize = 200;
    let muted = crate::audio::master().is_some_and(|(_, m)| m);
    let outs = crate::audio::endpoints(false);
    let ins = crate::audio::endpoints(true);
    let can_default = crate::audio::can_set_default();
    let mut items = vec![
        Item::new(MUTE, if muted { "Unmute" } else { "Mute" }).icon(if muted {
            '\u{E767}'
        } else {
            '\u{E74F}'
        }),
    ];
    if let Some(m) = crate::audio::mic_muted() {
        items.push(
            Item::new(
                MIC_MUTE,
                if m {
                    "Unmute microphone"
                } else {
                    "Mute microphone"
                },
            )
            .icon(if m { '\u{E720}' } else { '\u{EC54}' }),
        );
    }
    items.push(Item::sep());
    let device_items = |list: &[crate::audio::Endpoint], base: usize| -> Vec<Item> {
        list.iter()
            .enumerate()
            .map(|(i, d)| {
                let it = Item::new(base + i, &d.name).checked(d.default);
                if can_default || d.default {
                    it
                } else {
                    it.disabled(true)
                }
            })
            .collect()
    };
    if !outs.is_empty() {
        items.push(Item::sub("Output device", device_items(&outs, OUT)).icon('\u{E7F5}'));
    }
    if !ins.is_empty() {
        items.push(Item::sub("Input device", device_items(&ins, IN)).icon('\u{E720}'));
    }
    items.push(Item::sep());
    items.push(Item::new(MIXER, "Volume mixer").icon('\u{E9E9}'));
    items.push(Item::new(LEGACY, "Legacy volume mixer").icon('\u{E995}'));
    items.push(Item::sep());
    items.push(Item::new(SETTINGS, "Sound settings").icon(icons::SETTINGS));
    items.push(Item::new(PANEL, "Playback devices (control panel)").icon('\u{E7F5}'));
    items.push(Item::new(RECORDING, "Recording devices (control panel)").icon('\u{E720}'));
    let Some(picked) = run_popup(bar, items) else {
        return;
    };
    match picked {
        MUTE => crate::audio::toggle_master_mute(),
        MIC_MUTE => {
            if let Some(m) = crate::audio::mic_muted() {
                crate::audio::set_mic_muted(!m);
            }
        }
        MIXER => {
            if let Some(Some(anchor)) = with_bar(bar, |b| {
                shared(|s| s.theme).map(|t| (b.anchor_for(Hit::Volume), b.edge == Edge::Bottom, t))
            }) {
                crate::mixer::toggle(anchor.0, anchor.1, anchor.2, MIXER_ALL.with(|c| c.get()));
            }
        }
        LEGACY => crate::apps::open("sndvol.exe"),
        SETTINGS => crate::apps::open("ms-settings:sound"),
        PANEL => crate::apps::run("control.exe", "mmsys.cpl,,0"),
        RECORDING => crate::apps::run("control.exe", "mmsys.cpl,,1"),
        n if (OUT..OUT + outs.len()).contains(&n) => {
            crate::audio::set_default(&outs[n - OUT].id);
        }
        n if (IN..IN + ins.len()).contains(&n) => {
            crate::audio::set_default(&ins[n - IN].id);
        }
        _ => {}
    }
    repaint_all();
}

fn beckon_menu(bar: HWND) {
    use crate::popup::{icons, Item};
    const SETTINGS: usize = 1;
    const MENU: usize = 2;
    const PINS: usize = 3;
    const PIN_FOLDER: usize = 4;
    const NEW_GROUP: usize = 5;
    const UPDATE: usize = 6;
    const PROFILE_SAVE: usize = 7;
    const PROFILE_MANAGE: usize = 8;
    const REPORT: usize = 9;
    const PROFILE: usize = 100;
    let profiles = crate::profiles::list();
    let active = crate::profiles::active();
    let mut sub: Vec<Item> = profiles
        .iter()
        .enumerate()
        .map(|(i, p)| Item::new(PROFILE + i, &p.name).checked(active.as_deref() == Some(&p.name)))
        .collect();
    if !sub.is_empty() {
        sub.push(Item::sep());
    }
    sub.push(Item::new(PROFILE_SAVE, "Save current as new profile").icon(icons::ADD));
    sub.push(Item::new(PROFILE_MANAGE, "Manage profiles…").icon(icons::SETTINGS));
    let mut items = vec![
        Item::new(PIN_FOLDER, "Pin a folder to the bar…").icon(icons::FOLDER),
        Item::new(NEW_GROUP, "New group on the bar").icon(icons::NEW_GROUP),
        Item::sep(),
    ];
    let update = crate::update::available();
    if let Some(u) = &update {
        items.push(
            Item::new(UPDATE, &format!("Update Beckon to {}", u.version)).icon(icons::UPDATE),
        );
        items.push(Item::sep());
    }
    items.push(Item::sub("Profiles", sub).icon('\u{E77B}'));
    items.push(Item::new(SETTINGS, "Beckon settings").icon(crate::gear::GLYPH));
    items.push(Item::new(MENU, "Open the cursor menu").icon(icons::MENU));
    items.push(Item::new(PINS, "Edit pins").icon(icons::EDIT));
    items.push(Item::new(REPORT, "Report a problem…").icon(icons::REPORT));
    match run_popup(bar, items) {
        Some(SETTINGS) => crate::app::open_settings(shared(|s| s.main).unwrap_or_default()),
        Some(UPDATE) => {
            if let Some(u) = update {
                crate::update::install(u);
            }
        }
        Some(REPORT) => crate::report::window::open(),
        Some(MENU) => post_action(Action::Menu(MenuSection::Full)),
        Some(PROFILE_SAVE) => {
            crate::profiles::save_current(None);
            crate::settings::open_profiles();
        }
        Some(PROFILE_MANAGE) => crate::settings::open_profiles(),
        Some(n) if n >= PROFILE => {
            if let Some(p) = profiles.get(n - PROFILE) {
                crate::profiles::apply(&p.name);
            }
        }
        Some(PINS) => crate::settings::open_pins(shared(|s| s.main).unwrap_or_default()),
        Some(PIN_FOLDER) => {
            if let Some(path) = crate::settings::pick(bar, true) {
                let mut pins = crate::pins::Pins::load();
                if pins.add_bar(crate::pins::for_path(&path)) {
                    pins.save();
                }
                reload_pins();
            }
        }
        Some(NEW_GROUP) => {
            let mut pins = crate::pins::Pins::load();
            pins.new_group();
            pins.save();
            reload_pins();
            crate::settings::open_pins(shared(|s| s.main).unwrap_or_default());
        }
        _ => {}
    }
}

/// Where the start menu opens for a Windows key press with the pointer at `pt`:
/// above the Beckon button of the bar on that monitor (revealing it if hidden).
pub fn start_anchor(pt: POINT) -> Option<POINT> {
    let found = BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let i = bars.iter().position(|x| x.on_monitor(pt)).unwrap_or(0);
        let Some(bar) = bars.get_mut(i) else {
            return Some(None);
        };
        bar.force_reveal();
        let r = bar.full_rect;
        let s = bar.scale();
        let beckon = bar.layout.beckon;
        let x = bar.rect.left + ((beckon.x + beckon.w / 2.0) * s) as i32;
        let y = if bar.edge == Edge::Bottom {
            r.top
        } else {
            r.bottom
        };
        Some(Some((POINT { x, y }, bar.hwnd)))
    });
    match found {
        Some(Some((p, hwnd))) => {
            paint(hwnd);
            Some(p)
        }
        Some(None) => None,
        None => {
            reveal_later(pt);
            None
        }
    }
}

/// Runs a Windows key shortcut (Win+N, Win+1..9, Win+B, Win+T, Win+Alt+D) on
/// the bar of the monitor under `pt`. `n` is the item number for Win+1..9, from 0.
pub fn shortcut(sc: crate::winkey::Shortcut, n: usize, pt: POINT) {
    use crate::winkey::Shortcut;
    let hwnd = BARS.with(|b| {
        let mut bars = b.try_borrow_mut().ok()?;
        let on_monitor = |x: &Bar| {
            let m = x.monitor.rect;
            pt.x >= m.left && pt.x < m.right && pt.y >= m.top && pt.y < m.bottom
        };
        let i = match sc {
            // The tray may only be on the main monitor's bar.
            Shortcut::Tray => bars
                .iter()
                .position(|x| on_monitor(x) && x.layout.overflow.is_some())
                .or_else(|| bars.iter().position(|x| x.layout.overflow.is_some())),
            Shortcut::TaskCommit => {
                let (_, bar) = STEP.with(|c| c.get())?;
                bars.iter().position(|x| x.hwnd.0 as isize == bar)
            }
            _ => bars.iter().position(on_monitor),
        }
        .or((!bars.is_empty()).then_some(0))?;
        let bar = bars.get_mut(i)?;
        bar.last_inside = std::time::Instant::now();
        bar.reveal_for("a Windows key shortcut");
        Some(bar.hwnd)
    });
    let Some(hwnd) = hwnd else {
        return;
    };
    match sc {
        Shortcut::Notifications => {
            if let Some(plan) = with_bar(hwnd, |b| b.click_plan(Hit::Bell)) {
                run_click(plan);
            }
        }
        Shortcut::Calendar => {
            if let Some(plan) = with_bar(hwnd, |b| b.click_plan(Hit::Clock)) {
                run_click(plan);
            }
        }
        Shortcut::Tray => {
            let plan = with_bar(hwnd, |b| {
                b.layout
                    .overflow
                    .is_some()
                    .then(|| b.click_plan(Hit::Overflow))
            });
            if let Some(Some(plan)) = plan {
                run_click(plan);
            }
        }
        Shortcut::Number => {
            let plan = with_bar(hwnd, |b| {
                let mut items: Vec<(f32, Hit)> = b
                    .layout
                    .pins
                    .iter()
                    .map(|(r, i)| (r.x, Hit::Pin(*i)))
                    .chain(b.layout.tasks.iter().map(|(r, h)| (r.x, Hit::Task(*h))))
                    .collect();
                items.sort_by(|a, b| a.0.total_cmp(&b.0));
                items.get(n).map(|(_, hit)| b.click_plan(*hit))
            });
            if let Some(Some(plan)) = plan {
                run_click(plan);
            }
        }
        Shortcut::TaskStep => {
            let prev = STEP.with(|c| c.get()).map(|(h, _)| h);
            let picked = with_bar(hwnd, |b| {
                let mut tasks: Vec<(f32, isize)> =
                    b.layout.tasks.iter().map(|(r, h)| (r.x, *h)).collect();
                tasks.sort_by(|a, b| a.0.total_cmp(&b.0));
                if tasks.is_empty() {
                    return None;
                }
                let next = prev
                    .and_then(|p| tasks.iter().position(|(_, h)| *h == p))
                    .map_or(0, |i| (i + 1) % tasks.len());
                let h = tasks[next].1;
                b.hover = Some(Hit::Task(h));
                Some((
                    h,
                    b.anchor_for(Hit::Task(h)),
                    b.edge == Edge::Bottom,
                    b.windows_of(Hit::Task(h)),
                ))
            })
            .flatten();
            if let Some((h, anchor, above, wins)) = picked {
                STEP.with(|c| c.set(Some((h, hwnd.0 as isize))));
                if shared(|s| s.cfg.previews).unwrap_or(false) {
                    if let Some(theme) = shared(|s| s.theme) {
                        crate::preview::hover(wins, anchor, above, theme);
                    }
                }
            }
        }
        Shortcut::TaskCommit => {
            if let Some((h, _)) = STEP.with(|c| c.take()) {
                crate::preview::hide();
                with_bar(hwnd, |b| b.hover = None);
                crate::winlist::activate(util::isize_to_hwnd(h));
            }
        }
        Shortcut::QuickSettings | Shortcut::Search | Shortcut::Clipboard => {}
    }
    paint(hwnd);
}

/// Right-click menu for a pin on the bar.
fn pin_menu(bar: HWND, index: usize, running: Vec<HWND>) {
    use crate::popup::{icons, Image, Item};
    const CLOSE: usize = 6;
    const CLOSE_ALL: usize = 7;
    const WIN: usize = 200;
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
    let real_folder = !pin.group && crate::pins::is_dir(&pin.target);
    let mut items = window_items(&running, WIN);
    if real_folder {
        items.push(Item::new(OPEN, "Open folder").icon(icons::FOLDER_OPEN));
    } else if !pin.group {
        let open = Item::new(OPEN, &format!("Open {}", pin.name));
        items.push(if crate::pins::is_url(&pin.target) {
            open.icon(icons::OPEN)
        } else {
            open.image(Image::Target(pin.target.clone()))
        });
    }
    items.push(Item::new(EDIT, "Edit").icon(icons::EDIT));
    if index > 0 {
        items.push(Item::new(LEFT, "Move left").icon(icons::LEFT));
    }
    if index + 1 < count {
        items.push(Item::new(RIGHT, "Move right").icon(icons::RIGHT));
    }
    items.push(Item::sep());
    items.push(Item::new(UNPIN, "Unpin from the bar").icon(icons::UNPIN));
    match running.len() {
        0 => {}
        1 => items.push(Item::new(CLOSE, "Close window").icon(icons::CLOSE).danger()),
        n => items.push(
            Item::new(CLOSE_ALL, &format!("Close all {n} windows"))
                .icon(icons::CLOSE_ALL)
                .danger(),
        ),
    }
    let cmd = run_popup(bar, items);
    match cmd {
        Some(OPEN) => crate::pins::launch(&pin),
        Some(CLOSE | CLOSE_ALL) => {
            for h in &running {
                crate::winlist::close(*h);
            }
        }
        Some(n) if n >= WIN => {
            if let Some(h) = running.get(n - WIN) {
                crate::winlist::activate(*h);
            }
        }
        Some(EDIT) => crate::settings::open_pins(main),
        Some(c @ (UNPIN | LEFT | RIGHT)) => {
            let mut pins = crate::pins::Pins::load();
            // The pins are read again: they may have changed while the menu was open.
            let n = pins.bar.len();
            let ok = match c {
                UNPIN => index < n,
                LEFT => index > 0 && index < n,
                _ => index + 1 < n,
            };
            if ok {
                match c {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_apps_pulse_until_their_window_is_there() {
        assert!(has_windows(r"C:\Apps\Steam.exe"));
        assert!(has_windows(r"shell:AppsFolder\Valve.Steam"));
        assert!(has_windows(r"C:\Links\Brave.LNK"));
        assert!(!has_windows("https://example.com/a.exe?b"));
        assert!(!has_windows(r"C:\Users"));
        assert!(!has_windows(r"C:\notes.txt"));
        let s = Starting {
            target: String::new(),
            since: std::time::Instant::now(),
            windows: vec![(5, 2)],
        };
        assert!(!s.over());
        assert_eq!(s.windows_on(HWND(5 as *mut _)), 2);
        assert_eq!(s.windows_on(HWND(6 as *mut _)), 0);
    }

    #[test]
    fn a_menu_does_not_start_the_hide_delay_again() {
        let left = std::time::Instant::now();
        let at = |t: u32| left + ms(t);
        let stays = |held_until: u32, now: u32| stays_for(left, 400, at(held_until), at(now));
        // Nothing holds it: the delay, from when the pointer left.
        assert_eq!(stays(0, 0), ms(400));
        assert_eq!(stays(0, 400), ms(0));
        // A preview that went in the meantime changes nothing.
        assert_eq!(stays(300, 300), ms(100));
        // After a menu that was open for long, only a moment.
        assert_eq!(stays(5100, 5000), ms(100));
        assert_eq!(stays(5100, 5100), ms(0));
    }

    #[test]
    fn a_pressed_button_shrinks_alone() {
        let run = Run::new(PRESSED, PRESSED, 0, Curve::Out);
        let press = Some((Hit::Bell, run));
        assert_eq!(press_scale(press, Hit::Bell), PRESSED);
        assert_eq!(press_scale(press, Hit::Volume), 1.0);
        assert_eq!(press_scale(None, Hit::Bell), 1.0);
        assert!(gives_way(Hit::Pin(0)) && !gives_way(Hit::Clock));
    }

    #[test]
    fn a_dropped_button_goes_where_the_line_was() {
        // Button 1 stands for two windows; 9 is on another monitor's bar.
        let buttons = [vec![1], vec![2, 3], vec![4]];
        let drop = |from, slot| {
            let mut order = vec![1, 2, 9, 3, 4];
            move_button(&mut order, &buttons, from, slot);
            order.retain(|h| *h != 9);
            order
        };
        // On itself, either half: nothing moves.
        assert_eq!(drop(1, 1), [1, 2, 3, 4]);
        assert_eq!(drop(1, 2), [1, 2, 3, 4]);
        assert_eq!(drop(2, 2), [1, 2, 3, 4]);
        assert_eq!(drop(0, 0), [1, 2, 3, 4]);
        // To the front, the end, and in between.
        assert_eq!(drop(1, 0), [2, 3, 1, 4]);
        assert_eq!(drop(1, 3), [1, 4, 2, 3]);
        assert_eq!(drop(0, 2), [2, 3, 1, 4]);
    }

    #[test]
    fn a_closed_neighbour_is_passed_over() {
        let mut order = vec![1, 3, 4];
        move_button(&mut order, &[vec![1], vec![2], vec![3], vec![4]], 3, 1);
        assert_eq!(order, [1, 4, 3]);
    }

    #[test]
    fn the_window_reaches_the_screen_edge_from_nearby() {
        use super::edge_reach;
        assert_eq!(edge_reach(8, 1.0), 8);
        assert_eq!(edge_reach(0, 1.0), 0);
        assert_eq!(edge_reach(36, 1.5), 36);
        // Set far from the edge: the space belongs to the window behind.
        assert_eq!(edge_reach(100, 1.0), 0);
        assert_eq!(edge_reach(-4, 1.0), 0);
    }

    #[test]
    fn the_ends_of_the_bar_count_as_its_first_and_last_button() {
        use super::off_the_ends;
        assert_eq!(off_the_ends(100.0, 100.0, 500.0), 104.0);
        assert!(off_the_ends(499.0, 100.0, 500.0) < 496.0);
        assert_eq!(off_the_ends(250.0, 100.0, 500.0), 250.0);
        // Beside the bar is beside the bar.
        assert_eq!(off_the_ends(99.0, 100.0, 500.0), 99.0);
        assert_eq!(off_the_ends(500.0, 100.0, 500.0), 500.0);
    }

    #[test]
    fn the_full_date_names_the_day_once() {
        use super::with_weekday;
        let day = "Friday";
        assert_eq!(
            with_weekday("Friday, December 25, 2026", day),
            "Friday, December 25, 2026"
        );
        assert_eq!(
            with_weekday("25 December 2026", day),
            "Friday, 25 December 2026"
        );
    }

    #[test]
    fn a_window_with_room_has_the_bar_where_its_own_would_be() {
        use super::{middle, roomy_width};
        for space in [3440, 1919] {
            for need in [901, 902, 1500, 2063, 2064, 3000] {
                let w = roomy_width(space, 2064, need);
                assert!(w >= need && w <= space.max(need) + 1);
                let window = (space - w) / 2;
                let (left, right) = middle(w, need);
                if need <= space {
                    assert_eq!(window + left, (space - need) / 2, "{space} {need}");
                }
                assert_eq!(right - left, need);
            }
        }
        // Up to the limit the window is the same for every width.
        assert_eq!(roomy_width(3440, 2064, 900), roomy_width(3440, 2064, 2000));
    }

    #[test]
    fn the_pointer_wakes_a_sleeping_bar() {
        use super::{Wake, Woken, POINT, RECT};
        let at = |x, y| POINT { x, y };
        let m = RECT {
            left: 0,
            top: 0,
            right: 3440,
            bottom: 1440,
        };
        let hidden = |shared| Wake::AtEdge {
            m,
            bottom: true,
            shared,
        };
        assert_eq!(hidden(false).by_pointer(at(50, 1439)), Some(Woken::AtEdge));
        assert_eq!(hidden(false).by_pointer(at(50, 1400)), None);
        // The mouse was pushed on past the edge, or over the next monitor.
        assert_eq!(hidden(false).by_pointer(at(50, 1500)), Some(Woken::AtEdge));
        assert_eq!(hidden(true).by_pointer(at(50, 1500)), None);
        assert_eq!(hidden(false).by_pointer(at(4000, 1439)), None);

        let shown = Wake::Leaves {
            r: RECT {
                left: 1000,
                top: 1384,
                right: 2440,
                bottom: 1436,
            },
            m,
            bottom: true,
            shared: false,
        };
        assert_eq!(shown.by_pointer(at(1500, 1400)), None);
        assert_eq!(shown.by_pointer(at(1500, 1500)), None);
        assert_eq!(shown.by_pointer(at(1500, 1300)), Some(Woken::Left));
        assert_eq!(Wake::Focus.by_pointer(at(1500, 1439)), None);
    }

    #[test]
    fn a_resting_pointer_keeps_a_bar_hidden_by_typing_away() {
        use super::{rests_since_typing, typed_at, POINT};
        let at = |x, y| POINT { x, y };
        assert!(!rests_since_typing(at(5, 5)));
        *typed_at() = Some(at(100, 1439));
        assert!(rests_since_typing(at(100, 1439)));
        assert!(rests_since_typing(at(103, 1437)));
        assert!(!rests_since_typing(at(104, 1439)));
        // Once it moved, coming back to the same spot counts as a move too.
        assert!(!rests_since_typing(at(100, 1439)));
    }
}
