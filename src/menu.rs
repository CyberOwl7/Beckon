//! The cursor menu: a panel that opens at the mouse pointer with a search box,
//! open windows, apps and commands. Fully keyboard driven.

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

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

use crate::app::MenuSection;
use crate::layout::Snap;
use crate::render::{Painter, RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::{apps, layout, rank, search, system, util, winlist};

const CLASS: &str = "Beckon.Menu";
const TIMER_CARET: usize = 1;
const TIMER_LAPSE: usize = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_MENU_REACTIVATE: u32 = WM_APP + 30;
/// The radio states (Wi-Fi, Bluetooth) were read in the background.
const WM_MENU_RADIOS: u32 = WM_APP + 31;
/// A mouse button went down outside the menu (seen by the mouse hook).
const WM_MENU_CLICKAWAY: u32 = WM_APP + 32;
/// A press closed the menu this recently (ms): the button or gesture that opens
/// the menu, released after that press, must not open it again.
const CLICKAWAY_GRACE_MS: u64 = 500;
/// While typing, the menu moves up only when it would be left lower than this
/// (DIPs).
const LEAST_H: f32 = 320.0;
/// Unless it asks for the menu at least this far away (DIPs).
const ELSEWHERE: f32 = 40.0;
/// The names of apps have been read.
const WM_MENU_NAMES: u32 = WM_APP + 33;

/// The menu window, for the radio worker thread to post to.
static MENU_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Runs on the radio worker thread: asks the menu to show the new states.
fn post_radios_changed() {
    post_to_menu(WM_MENU_RADIOS);
}

fn post_names_read() {
    post_to_menu(WM_MENU_NAMES);
}

fn post_to_menu(msg: u32) {
    let h = MENU_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(util::isize_to_hwnd(h)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

const PAD: f32 = 8.0;
const SEARCH_H: f32 = 40.0;
const HEADER_H: f32 = 26.0;
const ROW_H: f32 = 36.0;
/// After scrolling rows with the wheel this long without a turn, sliders react to it again.
const WHEEL_PAUSE: std::time::Duration = std::time::Duration::from_millis(600);
/// Where the rows start, under the search box.
const ROWS_TOP: f32 = PAD + SEARCH_H + PAD;
const SLIDER_H: f32 = 44.0;
const TILES_H: f32 = 66.0;
/// The low row of sound buttons under the volume slider.
const SOUND_H: f32 = 40.0;
/// Width of its icon-only buttons.
const SOUND_ICON_W: f32 = 36.0;
const NOW_H: f32 = 52.0;
const TILE_GAP: f32 = 6.0;
/// One cell of the pinned-apps strip above the footer.
const PIN_CELL: f32 = 44.0;
/// Rows of pins shown at once; more scroll.
const PIN_ROWS: usize = 2;

/// Height of the icon row at the bottom (none when it has no icons).
/// The bottom row: the commands button and the footer icons. Always shown,
/// because the commands button lives there.
fn footer_h(_n: usize) -> f32 {
    44.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Settings,
    Mixer,
    TaskManager,
    Explorer,
    ShowDesktop,
    Lock,
    EditConfig,
    Quit,
    Notes,
}

const COMMANDS: [(Command, &str, &str); 9] = [
    (
        Command::Notes,
        "Quick notes",
        "Jot something down; saved as you type",
    ),
    (Command::Settings, "Settings", "Windows settings"),
    (
        Command::Mixer,
        "Volume mixer",
        "Volume of every device and app",
    ),
    (Command::TaskManager, "Task Manager", "See what is running"),
    (Command::Explorer, "File Explorer", "Browse files"),
    (
        Command::ShowDesktop,
        "Show desktop",
        "Minimize every window",
    ),
    (Command::Lock, "Lock", "Lock this PC"),
    (
        Command::EditConfig,
        "Beckon settings",
        "Bar, start menu, hotkeys, zones",
    ),
    (
        Command::Quit,
        "Quit Beckon",
        "Bring back the Windows taskbar",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliderId {
    Volume,
    /// An app's volume, by `app_id` of its key: the list is sorted anew on
    /// every rebuild, also in the middle of a drag.
    App(u64),
    /// Brightness of the monitor with this HMONITOR.
    Brightness(isize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileId {
    Mute,
    DarkMode,
    Previous,
    PlayPause,
    Next,
    WiFi,
    Bluetooth,
    NightLight,
    Snap(Snap),
    /// A zone of the target window's monitor, by index.
    Zone(usize),
    EditZones,
    /// Switch to the virtual desktop with this index.
    Desktop(usize),
    NewDesktop,
    Mixer,
    /// Do not disturb (Focus).
    Dnd,
    /// HDR on a display, by index into `toggles::hdr_displays()`.
    Hdr(usize),
    /// Switch to a profile, by index into `profiles::list()`.
    Profile(usize),
}

impl TileId {
    /// A button that presses a media key, shown while there is no media.
    fn is_media_key(self) -> bool {
        matches!(self, TileId::Previous | TileId::PlayPause | TileId::Next)
    }

    fn glyph(self) -> char {
        match self {
            TileId::Mute => '\u{E74F}',
            TileId::DarkMode => '\u{E790}',
            TileId::Previous => '\u{E892}',
            // Only shown while there is no media: a player's own row has the rest.
            TileId::PlayPause => crate::media::play_glyph(false),
            TileId::Next => '\u{E893}',
            TileId::WiFi => '\u{E701}',
            TileId::Bluetooth => '\u{E702}',
            TileId::NightLight => '\u{E706}',
            TileId::EditZones => '\u{E70F}',
            TileId::Desktop(_) => '\u{E7C4}',
            TileId::NewDesktop => '\u{E710}',
            TileId::Mixer => '\u{E9E9}',
            TileId::Dnd => '\u{E708}',
            TileId::Profile(_) => '\u{E77B}',
            TileId::Hdr(_) => '\u{E7F4}',
            TileId::Snap(_) | TileId::Zone(_) => ' ',
        }
    }
}

#[derive(Debug, Clone)]
struct Tile {
    id: TileId,
    label: String,
    active: bool,
    /// Drawn as a small screen with this region filled, instead of a glyph.
    preview: Option<layout::Frac>,
}

fn tile(id: TileId, label: &str, active: bool) -> Tile {
    Tile {
        id,
        label: label.into(),
        active,
        preview: match id {
            TileId::Snap(s) => Some(s.frac()),
            _ => None,
        },
    }
}

#[derive(Debug, Clone)]
enum Kind {
    Window(isize),
    App(apps::App),
    Command(Command),
    /// A file, browser tab or Settings page.
    Found(crate::find::Found),
    /// One app's media: cover art, title and artist (opens the app), and its
    /// own previous, play/pause and next buttons. Columns as in [`now_parts`].
    NowPlaying(crate::media::NowPlaying),
    Slider(SliderId, u32),
    Tiles(Vec<Tile>),
    /// Mute, the media keys and the mixer, in a lower row than [`Kind::Tiles`].
    Sound(Vec<Tile>),
    /// A clipboard history entry, by index (newest first).
    Clip(usize),
    /// A pinned clipboard snippet, by index.
    Snippet(usize),
    /// A device's battery, or the PC's own (opens its Windows settings).
    Battery(crate::battery::Battery),
    Note,
}

impl Kind {
    fn height(&self) -> f32 {
        match self {
            Kind::Slider(..) => SLIDER_H,
            Kind::Tiles(_) => TILES_H,
            Kind::Sound(_) => SOUND_H,
            Kind::NowPlaying(_) => NOW_H,
            _ => ROW_H,
        }
    }
}

/// The track of a slider row.
fn slider_track(r: RectF) -> RectF {
    let x = r.x + 150.0;
    RectF::new(
        x,
        r.y + r.h / 2.0 - 2.0,
        (r.x + r.w - 52.0 - x).max(40.0),
        4.0,
    )
}

/// Whether a press at `x` is on the track of a slider row (or its knob), not
/// on its name or number.
fn on_track(r: RectF, x: f32) -> bool {
    let t = slider_track(r);
    x >= t.x - 10.0 && x <= t.x + t.w + 10.0
}

/// The X of a window's row, shown while the pointer is on the row.
fn close_rect(r: RectF) -> RectF {
    RectF::new(r.x + r.w - 34.0, r.y + (r.h - 28.0) / 2.0, 28.0, 28.0)
}

/// Where a menu of `size` goes that opens at `at`: above or below it, or
/// `beside` it. All in screen pixels.
fn place_at(
    at: POINT,
    size: (i32, i32),
    above: bool,
    beside: bool,
    work: &RECT,
    gap: i32,
) -> (i32, i32) {
    let (w, h) = size;
    let y = if above { at.y - gap - h } else { at.y + gap };
    let x = match beside {
        false => at.x - w / 2,
        true if at.x + gap + w + gap <= work.right => at.x + gap,
        true => at.x - gap - w,
    };
    (
        util::keep_inside(x, w, work.left, work.right, gap),
        util::keep_inside(y, h, work.top, work.bottom, gap),
    )
}

/// Where a menu starts, and how high it is, that keeps its top at `y` and wants
/// to be `h` high: it ends at `bottom` at the latest. Only one that would be
/// left with less than `least` moves up. All in screen pixels.
fn grow_down(y: i32, h: i32, bottom: i32, least: i32) -> (i32, i32) {
    let h = h.min((bottom - y).max(least));
    (y.min(bottom - h), h)
}

/// Equal-width tiles across a tiles row.
fn tile_rects(r: RectF, n: usize) -> Vec<RectF> {
    if n == 0 {
        return Vec::new();
    }
    let inner = r.inset(4.0, 4.0);
    let w = (inner.w - TILE_GAP * (n as f32 - 1.0)) / n as f32;
    (0..n)
        .map(|i| RectF::new(inner.x + i as f32 * (w + TILE_GAP), inner.y, w, inner.h))
        .collect()
}

/// The buttons of a sound row: small squares for the media keys, the rest of
/// the width shared by the others.
fn sound_rects(r: RectF, tiles: &[Tile]) -> Vec<RectF> {
    let inner = r.inset(4.0, 4.0);
    let small = tiles.iter().filter(|t| t.id.is_media_key()).count();
    let wide = (tiles.len() - small).max(1) as f32;
    let gaps = TILE_GAP * tiles.len().saturating_sub(1) as f32;
    let wide_w = (inner.w - gaps - small as f32 * SOUND_ICON_W) / wide;
    let mut x = inner.x;
    tiles
        .iter()
        .map(|t| {
            let w = if t.id.is_media_key() {
                SOUND_ICON_W
            } else {
                wide_w
            };
            let tr = RectF::new(x, inner.y, w, inner.h);
            x += w + TILE_GAP;
            tr
        })
        .collect()
}

/// The parts of a now-playing row: the song, then its three buttons.
fn now_parts(r: RectF) -> [RectF; 4] {
    let b = 36.0;
    let x = r.x + r.w - 4.0 - 3.0 * b;
    let btn = |i: f32| RectF::new(x + i * b, r.y + (r.h - b) / 2.0, b, b);
    [
        RectF::new(r.x, r.y, x - 4.0 - r.x, r.h),
        btn(0.0),
        btn(1.0),
        btn(2.0),
    ]
}

/// Something in the menu to click on. A row by what it says, since rows may
/// move while the button is down.
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Commands,
    Pin(usize),
    Footer(crate::footer::Item),
    Row(String, String, usize),
}

#[derive(Debug, Clone)]
struct Row {
    kind: Kind,
    title: String,
    subtitle: String,
    /// Section heading drawn above this row when it starts a group.
    header: Option<&'static str>,
    /// How well it fits what is typed, to pick the best matches of all groups.
    score: u32,
}

struct Menu {
    hwnd: HWND,
    main: HWND,
    surface: Option<Surface>,
    dpi: u32,
    theme: Theme,
    theme_mode: crate::config::ThemeMode,
    width_dips: f32,
    /// Zone gap in pixels.
    gap: u32,
    section: MenuSection,
    query: crate::textbox::TextField,
    /// The left button went down in the search box; moving selects.
    selecting: bool,
    rows: Vec<Row>,
    selected: usize,
    /// Selected tile within a tiles row.
    col: usize,
    hover: Option<(usize, usize)>,
    /// The tile waiting for a confirming second press.
    /// Presses on risky footer icons and commands.
    confirm: crate::footer::Confirm,
    footer: Vec<crate::footer::Item>,
    /// Items in the ☰ pop-up; no ☰ button when empty.
    popup: Vec<crate::footer::Item>,
    footer_hover: Option<crate::footer::Item>,
    footer_rects: Vec<(RectF, crate::footer::Item)>,
    /// Full menu sections in order, and the Quick settings tiles.
    sections: Vec<String>,
    quick_tiles: Vec<String>,
    /// The bar's pins, mirrored in a strip above the footer.
    bar_pins: Vec<crate::pins::Pin>,
    /// First shown row of the pin strip.
    pin_scroll: usize,
    /// Pin cells drawn last frame: rect and index into `bar_pins`.
    pin_rects: Vec<(RectF, usize)>,
    pin_hover: Option<usize>,
    /// The commands button in the footer row.
    cmd_rect: Option<RectF>,
    cmd_hover: bool,
    /// The order of the now-playing rows while the menu is open.
    media: crate::media::Order,
    /// Show app volume sliders in quick settings.
    quick_apps: bool,
    /// Files and tabs from the search worker, the request they answer, and its query.
    found_extra: Vec<(u32, crate::find::Found)>,
    found_gen: u64,
    found_query: String,
    search: crate::config::Search,
    /// What the left button went down on: only that is clicked.
    down: Option<Target>,
    /// The slider row being dragged with the mouse.
    dragging: Option<usize>,
    row_rects: Vec<RectF>,
    /// How far the rows are scrolled, when not all fit.
    scroll: f32,
    coast: crate::anim::Coast,
    /// When the wheel last scrolled the rows.
    wheel_scrolled: Option<std::time::Instant>,
    /// The selected row at the last paint: a new one is scrolled into view.
    scrolled_to: usize,
    tracking: bool,
    caret_on: bool,
    visible: bool,
    /// Anchor point and whether the menu grows upward from it.
    anchor: POINT,
    above: bool,
    /// Beside the anchor instead: too high to fit above or below it. Settled
    /// when the menu opens.
    beside: Option<bool>,
    work: RECT,
    size_px: (i32, i32),
    /// The window's corner on the screen.
    pos: (i32, i32),
    /// The menu changes size at its lower end only, as while typing: the row
    /// under the pointer was just closed.
    keep_top: bool,
    /// The window that was active before the menu opened (for layout actions).
    previous: HWND,
    /// GetTickCount64 when the menu was last shown.
    opened_at: u64,
}

thread_local! {
    static MENU: RefCell<Option<Menu>> = const { RefCell::new(None) };
}

fn with_menu<R>(f: impl FnOnce(&mut Menu) -> R) -> Option<R> {
    MENU.with(|m| m.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn is_visible() -> bool {
    with_menu(|m| m.visible).unwrap_or(false)
}

/// The menu's window, once it was made.
pub fn window() -> Option<HWND> {
    with_menu(|m| m.hwnd)
}

/// The menu window while it is shown, else 0. For the mouse hook, which runs on
/// a thread of its own.
static SHOWN: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// When a click outside last closed the menu (GetTickCount64), else 0.
    static CLICKED_AWAY_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Called by the low-level mouse hook for every button press. A press outside
/// the menu closes it, wherever it lands: on another app, on a Beckon bar
/// (which never takes focus), or anywhere while the menu never got focus. The
/// press itself still goes through. Must stay cheap: it runs in the hook.
pub fn pointer_pressed(pt: POINT) {
    let h = SHOWN.load(Relaxed);
    if h == 0 || crate::popup::is_open() {
        return;
    }
    let hwnd = util::isize_to_hwnd(h);
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok()
            && pt.x >= r.left
            && pt.x < r.right
            && pt.y >= r.top
            && pt.y < r.bottom
        {
            return;
        }
        let at = crate::app::pack_point(pt);
        let _ = PostMessageW(Some(hwnd), WM_MENU_CLICKAWAY, WPARAM(0), at);
    }
}

/// Called when monitor brightness values arrive from the worker thread.
pub fn on_brightness() {
    system::take_brightness();
    let shown = with_menu(|m| {
        if m.visible && m.section == MenuSection::QuickSettings {
            m.rebuild_keep_selection();
            true
        } else {
            false
        }
    });
    if shown == Some(true) {
        layout_and_paint();
    }
}

/// Repaints with the new song when the menu is open.
pub fn on_media() {
    let shown = with_menu(|m| {
        if m.visible {
            m.rebuild_keep_selection();
        }
        m.visible
    });
    if shown == Some(true) {
        layout_and_paint();
    }
}

/// Batteries came, went or changed: the full menu and quick settings have
/// them, while nothing is typed.
pub fn on_batteries() {
    let listed = |m: &mut Menu| {
        matches!(m.section, MenuSection::Full | MenuSection::QuickSettings)
            && m.query.trim().is_empty()
    };
    if with_menu(listed) == Some(true) {
        on_media();
    }
}

/// Called when the app list finished loading.
pub fn on_apps_ready() {
    apps::take_ready();
    let hwnd = with_menu(|m| {
        if !m.visible {
            return None;
        }
        // With something typed, the best match may be one of them.
        if m.query.trim().is_empty() {
            m.rebuild_keep_selection();
        } else {
            m.rebuild_rows();
        }
        Some(m.hwnd)
    })
    .flatten();
    if hwnd.is_some() {
        layout_and_paint();
    }
}

/// Windows opened or closed: the rows of those that are gone go too. New ones
/// wait until the menu opens again, so the rows don't move under the pointer.
pub fn windows_changed() {
    let gone = with_menu(|m| {
        if !m.visible {
            return false;
        }
        let there: Vec<isize> = winlist::windows()
            .iter()
            .map(|w| w.hwnd.0 as isize)
            .collect();
        let gone: Vec<isize> = m
            .rows
            .iter()
            .filter_map(|r| match r.kind {
                Kind::Window(h) if !there.contains(&h) => Some(h),
                _ => None,
            })
            .collect();
        for h in &gone {
            m.remove_window(*h);
        }
        !gone.is_empty()
    });
    if gone == Some(true) {
        layout_and_paint();
        rehover();
    }
}

/// Opens the menu at `at` (screen pixels), or closes it if it is already open on the same section.
pub fn toggle(section: MenuSection, at: POINT, cfg: &crate::config::Config, main: HWND) {
    crate::bt::refresh_soon();
    if crate::battery::refresh_pc() {
        crate::bar::repaint_all();
    }
    if with_menu(|m| m.visible && m.section == section) == Some(true) {
        hide();
        return;
    }
    // The press on the bar button (or the menu's double-click) that asked for
    // this already closed the open menu: that was the toggle, so stay closed.
    // Asked for somewhere else, or something else, it comes up there.
    let away = CLICKED_AWAY_AT.with(|c| c.replace(0));
    let same = with_menu(|m| {
        let far = (ELSEWHERE * m.scale()) as i32;
        m.section == section && (m.anchor.x - at.x).abs() < far && (m.anchor.y - at.y).abs() < far
    });
    if same == Some(true)
        && away != 0
        && crate::util::now_ms().saturating_sub(away) < CLICKAWAY_GRACE_MS
    {
        return;
    }
    let _probe = crate::stats::probe("open cursor menu");
    if MENU.with(|m| m.borrow().is_none()) {
        match create(main) {
            Ok(menu) => MENU.with(|m| *m.borrow_mut() = Some(menu)),
            Err(e) => {
                tracing::error!("could not create menu: {e}");
                return;
            }
        }
    }
    apps::ensure_loaded(main);
    let theme = Theme::current(cfg.bar.theme, true);
    let hwnd = with_menu(|m| {
        let fg = unsafe { GetForegroundWindow() };
        if fg != m.hwnd {
            m.previous = fg;
        }
        m.theme = theme;
        m.theme_mode = cfg.bar.theme;
        m.width_dips = cfg.menu.width.clamp(320, 800) as f32;
        m.gap = cfg.zones.gap;
        m.section = section;
        m.query.clear();
        m.selected = 0;
        m.col = 0;
        m.hover = None;
        m.confirm.clear();
        let (row, popup) = crate::footer::lists(&cfg.footer);
        m.footer = crate::footer::items(&row);
        m.popup = crate::footer::items(&popup);
        m.footer_hover = None;
        m.sections.clone_from(&cfg.menu.sections);
        m.quick_tiles.clone_from(&cfg.menu.quick_tiles);
        MENU_HWND.store(m.hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);
        if section == MenuSection::QuickSettings {
            crate::toggles::refresh_radios(post_radios_changed);
        }
        m.bar_pins = crate::pins::Pins::load().bar;
        m.pin_scroll = 0;
        m.pin_hover = None;
        m.cmd_hover = false;
        m.media = crate::media::Order::now();
        m.quick_apps = cfg.mixer.quick_apps;
        // Silent apps stay only while the menu is open.
        QUICK_APPS.with(|q| q.borrow_mut().clear());
        m.search = cfg.search.clone();
        m.found_extra.clear();
        m.found_query.clear();
        m.down = None;
        m.dragging = None;
        m.coast.stop();
        m.scroll = 0.0;
        m.caret_on = true;
        m.anchor = at;
        m.beside = None;
        m.keep_top = false;
        m.place_for(at);
        m.rebuild_rows();
        m.hwnd
    });
    let Some(hwnd) = hwnd else { return };
    if section == MenuSection::QuickSettings {
        system::query_brightness(main);
    }
    apply_window_theme(hwnd, theme.dark);
    crate::panel::dress(hwnd);
    layout_and_paint();
    let (motion, dpi) = with_menu(|m| {
        m.visible = true;
        m.opened_at = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        (m.surface.as_ref().map(Surface::motion), m.dpi)
    })
    .unwrap_or((None, 96));
    SHOWN.store(hwnd.0 as isize, Relaxed);
    let rise = crate::panel::rise_dressed(hwnd, at.y, dpi);
    crate::panel::show(hwnd, SW_SHOW, motion, rise, crate::anim::PANEL_IN_MS);
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_CARET, 530, None);
    }
    winlist::activate(hwnd);
    unsafe {
        let _ = SetFocus(Some(hwnd));
    }
}

/// The clipboard history changed: rows point into it by index, so rebuild
/// them. A closed menu is left alone: it is rebuilt whenever it opens.
pub fn history_changed() {
    let shown = with_menu(|m| {
        if m.visible {
            m.rebuild_rows();
        }
        m.visible
    });
    if shown == Some(true) {
        layout_and_paint();
    }
}

pub fn hide() {
    crate::app::schedule_trim();
    // Re-read installed apps next time, to pick up installs and uninstalls.
    apps::invalidate();
    crate::preview::hide();
    SHOWN.store(0, Relaxed);
    let shown = with_menu(|m| {
        m.visible = false;
        (m.hwnd, m.surface.as_ref().map(Surface::motion))
    });
    if let Some((h, motion)) = shown {
        let _ = unsafe { KillTimer(Some(h), TIMER_CARET) };
        crate::panel::hide(h, motion);
    }
}

fn create(main: HWND) -> windows::core::Result<Menu> {
    unsafe {
        util::register_class(CLASS, Some(wndproc), Default::default())?;
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            util::pcwstr(&class),
            w!("Beckon"),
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
        Ok(Menu {
            hwnd,
            main,
            surface: None,
            dpi: 96,
            theme: Theme::current(crate::config::ThemeMode::System, true),
            theme_mode: crate::config::ThemeMode::System,
            width_dips: 440.0,
            gap: 8,
            section: MenuSection::Full,
            query: Default::default(),
            selecting: false,
            rows: Vec::new(),
            selected: 0,
            col: 0,
            hover: None,
            confirm: crate::footer::Confirm::default(),
            footer: Vec::new(),
            popup: Vec::new(),
            footer_hover: None,
            footer_rects: Vec::new(),
            sections: Vec::new(),
            quick_tiles: Vec::new(),
            bar_pins: Vec::new(),
            media: Default::default(),
            pin_scroll: 0,
            pin_rects: Vec::new(),
            pin_hover: None,
            cmd_rect: None,
            cmd_hover: false,
            quick_apps: true,
            found_extra: Vec::new(),
            found_gen: 0,
            found_query: String::new(),
            search: crate::config::Search::default(),
            down: None,
            dragging: None,
            row_rects: Vec::new(),
            scroll: 0.0,
            coast: Default::default(),
            wheel_scrolled: None,
            scrolled_to: 0,
            tracking: false,
            caret_on: true,
            visible: false,
            anchor: POINT::default(),
            above: false,
            beside: None,
            work: RECT::default(),
            size_px: (0, 0),
            pos: (0, 0),
            keep_top: false,
            previous: HWND::default(),
            opened_at: 0,
        })
    }
}

fn apply_window_theme(hwnd: HWND, dark: bool) {
    let v = windows::core::BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &v as *const _ as *const _,
            std::mem::size_of::<windows::core::BOOL>() as u32,
        );
    }
}

impl Menu {
    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn place_for(&mut self, at: POINT) {
        unsafe {
            let mon = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                self.work = mi.rcWork;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            self.dpi = dx.max(96);
        }
        // Open below the pointer unless that would run off the bottom half of the screen.
        let mid = (self.work.top + self.work.bottom) / 2;
        self.above = at.y > mid;
    }

    fn rebuild_rows(&mut self) {
        let q = self.query.trim().to_string();
        let mut rows: Vec<Row> = Vec::new();
        let show_windows = matches!(self.section, MenuSection::Full | MenuSection::Windows);
        let show_apps = matches!(self.section, MenuSection::Full | MenuSection::Apps);
        let show_commands = matches!(self.section, MenuSection::Full | MenuSection::Apps);

        let push_group = |rows: &mut Vec<Row>, header: &'static str, mut group: Vec<Row>| {
            if let Some(first) = group.first_mut() {
                first.header = Some(header);
            }
            rows.extend(group);
        };

        if show_windows {
            let limit = if self.section == MenuSection::Windows {
                14
            } else {
                7
            };
            let found = apps::with(|a| rank::windows(&q, a, self.previous, post_names_read));
            let group: Vec<Row> = found
                .into_iter()
                .take(limit)
                .map(|w| Row {
                    kind: Kind::Window(w.info.hwnd.0 as isize),
                    title: w.info.title,
                    subtitle: w.app,
                    header: None,
                    score: w.score,
                })
                .collect();
            push_group(&mut rows, "Windows", group);
            let (desks, cur) = crate::vdesk::list();
            if q.is_empty() && desks.len() > 1 {
                let mut tiles: Vec<Tile> = desks
                    .iter()
                    .enumerate()
                    .map(|(i, d)| tile(TileId::Desktop(i), &d.name, i == cur))
                    .collect();
                tiles.push(tile(TileId::NewDesktop, "New desktop", false));
                let group: Vec<Row> = tiles.chunks(4).map(|c| Row::tiles(c.to_vec())).collect();
                push_group(&mut rows, "Desktops", group);
            }
        }

        if show_apps {
            let all = apps::all();
            // With nothing typed, the bar's pins show in the strip at the bottom.
            let group: Vec<Row> = if q.is_empty() {
                Vec::new()
            } else {
                let mut scored: Vec<(u32, &apps::App)> = all
                    .iter()
                    .filter_map(|a| Some((rank::app(&q, a)?, a)))
                    .collect();
                scored.sort_by_key(|x| std::cmp::Reverse(x.0));
                scored
                    .into_iter()
                    .take(8)
                    .map(|(score, a)| Row {
                        kind: Kind::App(a.clone()),
                        title: a.name.clone(),
                        subtitle: "App".into(),
                        header: None,
                        score,
                    })
                    .collect()
            };
            let header = if q.is_empty() { "Pinned" } else { "Apps" };
            push_group(&mut rows, header, group);
            if !q.is_empty() && all.is_empty() {
                push_group(
                    &mut rows,
                    "Apps",
                    vec![Row {
                        kind: Kind::Note,
                        title: "Loading apps…".into(),
                        subtitle: String::new(),
                        header: None,
                        score: 0,
                    }],
                );
            }
        }

        // Commands live behind the footer's commands button; typing finds them.
        if show_commands && !q.is_empty() {
            let mut group: Vec<Row> = COMMANDS
                .iter()
                .filter_map(|(c, title, sub)| {
                    Some(Row {
                        kind: Kind::Command(*c),
                        title: (*title).into(),
                        subtitle: (*sub).into(),
                        header: None,
                        score: rank::command(&q, title)?,
                    })
                })
                .collect();
            group.sort_by_key(|r| std::cmp::Reverse(r.score));
            group.truncate(4);
            push_group(&mut rows, "Commands", group);
        }

        if show_apps && self.sections.iter().any(|s| s == "search")
            || self.section == MenuSection::Apps
        {
            if q != self.found_query {
                self.found_query.clone_from(&q);
                crate::find::keep_matching(&mut self.found_extra, &q);
                self.found_gen =
                    crate::find::request(&q, self.hwnd, self.search.files, self.search.tabs);
            }
            let row_of = |(score, f): (u32, crate::find::Found)| Row {
                title: f.title().to_string(),
                subtitle: f.subtitle(),
                kind: Kind::Found(f),
                header: None,
                score,
            };
            if let Some(answer) = crate::find::answer(&q) {
                push_group(&mut rows, ANSWER, vec![row_of(answer)]);
            }
            if self.search.settings {
                let group: Vec<Row> = by_habit(crate::find::settings(&q))
                    .into_iter()
                    .take(3)
                    .map(row_of)
                    .collect();
                push_group(&mut rows, "Settings", group);
            }
            let tabs = self
                .found_extra
                .iter()
                .filter(|(_, f)| matches!(f, crate::find::Found::Tab { .. }))
                .cloned()
                .collect();
            let tabs: Vec<Row> = by_habit(tabs).into_iter().take(5).map(row_of).collect();
            push_group(&mut rows, "Browser tabs", tabs);
            let files = self
                .found_extra
                .iter()
                .filter(|(_, f)| matches!(f, crate::find::Found::File { .. }))
                .cloned()
                .collect();
            let files: Vec<Row> = by_habit(files).into_iter().take(6).map(row_of).collect();
            push_group(&mut rows, "Files", files);
        }

        if self.section == MenuSection::Full && q.is_empty() {
            // Volume and media controls up front in the full menu.
            let mut quick = vec![Row::slider(SliderId::Volume, "Volume", system::volume())];
            quick.extend(sound_rows(self.media.list()));
            if self.quick_apps {
                quick.extend(app_sliders());
            }
            quick.retain(|r| !matches!(r.kind, Kind::Note));
            quick.extend(battery_rows());
            // The windows group stays first; quick controls go after it.
            let at = rows
                .iter()
                .position(|r| r.header.is_some() && r.header != Some("Windows"))
                .unwrap_or(rows.len());
            if let Some(first) = quick.first_mut() {
                first.header = Some("Quick settings");
            }
            rows.splice(at..at, quick);
        }

        match self.section {
            MenuSection::QuickSettings => {
                let mut group = vec![Row::slider(SliderId::Volume, "Volume", system::volume())];
                group.extend(sound_rows(self.media.list()));
                push_group(&mut rows, "Sound", group);
                if self.quick_apps {
                    let apps = app_sliders();
                    if !apps.is_empty() {
                        push_group(&mut rows, "Apps", apps);
                    }
                }

                let known = system::brightness();
                let mons = crate::monitors::all();
                let mut bright: Vec<Row> = known
                    .iter()
                    .filter_map(|b| {
                        let p = b.percent?;
                        let n = mons
                            .iter()
                            .find(|m| m.handle.0 as isize == b.monitor)
                            .map_or(0, |m| m.number);
                        let label = if known.len() > 1 {
                            format!("Display {n}")
                        } else {
                            "Display".into()
                        };
                        Some(Row::slider(
                            SliderId::Brightness(b.monitor),
                            &label,
                            Some(p),
                        ))
                    })
                    .collect();
                if bright.is_empty() {
                    bright.push(Row::note(if known.is_empty() {
                        "Reading monitor brightness…"
                    } else {
                        "These monitors don't allow brightness control (DDC/CI)"
                    }));
                }
                push_group(&mut rows, "Brightness", bright);
                push_group(&mut rows, "Batteries", battery_rows());

                let tiles: Vec<Tile> = self
                    .quick_tiles
                    .iter()
                    .filter_map(|name| {
                        Some(match name.as_str() {
                            "dark_mode" => tile(
                                TileId::DarkMode,
                                "Dark mode",
                                crate::theme::system_is_dark(),
                            ),
                            "night_light" => tile(
                                TileId::NightLight,
                                "Night light",
                                crate::toggles::night_light().unwrap_or(false),
                            ),
                            "wifi" => tile(
                                TileId::WiFi,
                                "Wi-Fi",
                                crate::toggles::radio(crate::toggles::RadioId::WiFi)
                                    .unwrap_or(false),
                            ),
                            "bluetooth" => tile(
                                TileId::Bluetooth,
                                "Bluetooth",
                                crate::toggles::radio(crate::toggles::RadioId::Bluetooth)
                                    .unwrap_or(false),
                            ),
                            "dnd" => tile(
                                TileId::Dnd,
                                "Do not disturb",
                                crate::toggles::dnd().unwrap_or(false),
                            ),
                            "mute" => tile(TileId::Mute, "Mute", system::muted()),
                            _ => return None,
                        })
                    })
                    .chain(
                        // Profiles: one tile each, the active one lit.
                        {
                            let active = crate::profiles::active();
                            self.quick_tiles
                                .iter()
                                .any(|t| t == "profiles")
                                .then(crate::profiles::list)
                                .unwrap_or_default()
                                .into_iter()
                                .enumerate()
                                .map(move |(i, p)| {
                                    let on = active.as_deref() == Some(p.name.as_str());
                                    tile(TileId::Profile(i), &p.name, on)
                                })
                        },
                    )
                    .chain(
                        // HDR: one tile per display that supports it.
                        self.quick_tiles
                            .iter()
                            .any(|t| t == "hdr")
                            .then(crate::toggles::hdr_displays)
                            .unwrap_or_default()
                            .into_iter()
                            .enumerate()
                            .map(|(i, d)| {
                                let short: String = d.name.chars().take(14).collect();
                                tile(TileId::Hdr(i), &format!("HDR {short}"), d.on)
                            }),
                    )
                    .collect();
                if !tiles.is_empty() {
                    let rows_: Vec<Row> = tiles.chunks(4).map(|c| Row::tiles(c.to_vec())).collect();
                    push_group(&mut rows, "System", rows_);
                }
            }
            MenuSection::Layout => {
                let target = self.layout_target();
                let mut group = vec![Row::note(&match target {
                    Some(h) => format!("Move {}", window_title(h)),
                    None => "No window to arrange".into(),
                })];
                if let Some(h) = target {
                    for chunk in layout::ALL.chunks(3) {
                        group.push(Row::tiles(
                            chunk
                                .iter()
                                .map(|(snap, label)| tile(TileId::Snap(*snap), label, false))
                                .collect(),
                        ));
                    }
                    push_group(&mut rows, "Layout", group);
                    let mut zone_rows = Vec::new();
                    if let Some((fracs, _)) = crate::overlay::zones_for_window(h, self.gap) {
                        let tiles: Vec<Tile> = fracs
                            .iter()
                            .enumerate()
                            .map(|(i, f)| Tile {
                                id: TileId::Zone(i),
                                label: format!("Zone {}", i + 1),
                                active: false,
                                preview: Some(*f),
                            })
                            .collect();
                        for chunk in tiles.chunks(4) {
                            zone_rows.push(Row::tiles(chunk.to_vec()));
                        }
                    }
                    zone_rows.push(Row::tiles(vec![tile(
                        TileId::EditZones,
                        "Edit zones",
                        false,
                    )]));
                    push_group(&mut rows, "Zones", zone_rows);
                } else {
                    push_group(&mut rows, "Layout", group);
                }
            }
            MenuSection::Clipboard => {
                let snippets: Vec<Row> = crate::clipboard::snippets()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        let clip = crate::clipboard::Clip::Text(s.text.clone());
                        search::score(&q, &s.text)?;
                        Some(Row {
                            kind: Kind::Snippet(i),
                            title: clip.label(),
                            subtitle: String::new(),
                            header: None,
                            score: 0,
                        })
                    })
                    .collect();
                push_group(&mut rows, "Snippets", snippets);
                let recent: Vec<Row> = crate::clipboard::history()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let label = c.label();
                        match c.text() {
                            Some(t) => search::score(&q, t)?,
                            None => search::score(&q, &label)?,
                        };
                        Some(Row {
                            kind: Kind::Clip(i),
                            title: label,
                            subtitle: String::new(),
                            header: None,
                            score: 0,
                        })
                    })
                    .collect();
                if recent.is_empty() && q.is_empty() {
                    let note = if crate::clipboard::enabled() {
                        "Nothing copied yet"
                    } else {
                        "Clipboard history is off in Settings"
                    };
                    push_group(&mut rows, "Recent", vec![Row::note(note)]);
                } else {
                    push_group(&mut rows, "Recent", recent);
                }
            }
            _ => {}
        }

        if self.section == MenuSection::Full {
            rows = order_groups(rows, &self.sections);
        }
        if !q.is_empty() && matches!(self.section, MenuSection::Full | MenuSection::Apps) {
            rows = best_first(rows);
        }

        if rows.is_empty() {
            rows.push(Row {
                kind: Kind::Note,
                title: "No matches".into(),
                subtitle: String::new(),
                header: None,
                score: 0,
            });
        }
        self.rows = rows;
        self.selected = self.first_selectable_from(0, 1);
        if q.is_empty() && self.is_current(self.selected) {
            // Enter goes to the window used before this one, like Alt+Tab.
            let next = self.selected + 1;
            if matches!(self.rows.get(next).map(|r| &r.kind), Some(Kind::Window(_))) {
                self.selected = next;
            }
        }
        self.col = 0;
    }

    /// Whether row `i` is the window the menu was opened over.
    fn is_current(&self, i: usize) -> bool {
        match self.rows.get(i).map(|r| &r.kind) {
            Some(Kind::Window(h)) => {
                winlist::listed_for(self.previous, &[util::isize_to_hwnd(*h)]).is_some()
            }
            _ => false,
        }
    }

    /// Takes a closed window's row out.
    fn remove_window(&mut self, hwnd: isize) {
        let at = self
            .rows
            .iter()
            .position(|r| matches!(r.kind, Kind::Window(h) if h == hwnd));
        let Some(i) = at else { return };
        let row = self.rows.remove(i);
        match self.rows.get_mut(i) {
            // The group's heading goes over to its next row.
            Some(next) if next.header.is_none() => next.header = row.header,
            _ => {}
        }
        if self.rows.is_empty() {
            self.rows.push(Row::note("No open windows"));
        }
        if self.selected > i {
            self.selected -= 1;
        }
        self.selected = self.first_selectable_from(self.selected.min(self.rows.len() - 1), 1);
        self.hover = None;
    }

    /// Rebuilds the rows but keeps the cursor where it was (for value updates).
    fn rebuild_keep_selection(&mut self) {
        let (sel, col) = (self.selected, self.col);
        let picked = self
            .rows
            .get(sel)
            .filter(|r| !r.title.is_empty())
            .map(|r| (r.title.clone(), r.subtitle.clone()));
        // A player is followed by its id: its song may be what changed.
        let player = |r: &Row| match &r.kind {
            Kind::NowPlaying(np) => Some(np.id),
            _ => None,
        };
        let picked_player = self.rows.get(sel).and_then(player);
        // Tile rows have no title: they are followed by the chosen tile.
        let picked_tile = self.rows.get(sel).and_then(|r| match &r.kind {
            Kind::Tiles(t) | Kind::Sound(t) => t.get(col).map(|t| t.id),
            _ => None,
        });
        let dragged = self.dragging.and_then(|i| match self.rows.get(i)?.kind {
            Kind::Slider(id, _) => Some(id),
            _ => None,
        });
        self.rebuild_rows();
        // Players coming or going move the sliders below them.
        // One that is gone keeps the drag, on no row.
        self.dragging = dragged.map(|id| {
            self.rows
                .iter()
                .position(|r| matches!(r.kind, Kind::Slider(s, _) if s == id))
                .unwrap_or(usize::MAX)
        });
        if let Some(id) = picked_player {
            if let Some(i) = self.rows.iter().position(|r| player(r) == Some(id)) {
                self.selected = i;
                self.col = col.min(self.tile_count(i).saturating_sub(1));
                return;
            }
        }
        if let Some(id) = picked_tile {
            let at = self
                .rows
                .iter()
                .enumerate()
                .find_map(|(i, r)| match &r.kind {
                    Kind::Tiles(t) | Kind::Sound(t) => {
                        Some((i, t.iter().position(|t| t.id == id)?))
                    }
                    _ => None,
                });
            if let Some((i, c)) = at {
                (self.selected, self.col) = (i, c);
                return;
            }
        }
        // Follow the same row if new rows (late search results) moved it.
        let sel = picked
            .and_then(|(t, s)| {
                self.rows
                    .iter()
                    .position(|r| r.title == t && r.subtitle == s)
            })
            .unwrap_or(sel);
        if self.selectable(sel) {
            self.selected = sel;
            self.col = col.min(self.tile_count(sel).saturating_sub(1));
        }
    }

    /// Whether the row is a line of buttons that Left and Right step through.
    fn has_buttons(&self, row: usize) -> bool {
        self.rows.get(row).is_some_and(|r| {
            matches!(
                r.kind,
                Kind::Tiles(_) | Kind::Sound(_) | Kind::NowPlaying(_)
            )
        })
    }

    fn tile_count(&self, row: usize) -> usize {
        match self.rows.get(row).map(|r| &r.kind) {
            Some(Kind::Tiles(t) | Kind::Sound(t)) => t.len(),
            Some(Kind::NowPlaying(_)) => 4,
            _ => 1,
        }
    }

    /// The window that layout actions move: the one in front before the menu opened.
    fn layout_target(&self) -> Option<HWND> {
        let h = self.previous;
        (!h.is_invalid() && unsafe { IsWindow(Some(h)).as_bool() } && winlist::is_task_window(h))
            .then_some(h)
    }

    fn selectable(&self, i: usize) -> bool {
        self.rows
            .get(i)
            .is_some_and(|r| !matches!(r.kind, Kind::Note))
    }

    fn first_selectable_from(&self, start: usize, step: isize) -> usize {
        let n = self.rows.len() as isize;
        if n == 0 {
            return 0;
        }
        let mut i = start as isize;
        for _ in 0..n {
            let idx = i.rem_euclid(n) as usize;
            if self.selectable(idx) {
                return idx;
            }
            i += step;
        }
        start.min(self.rows.len() - 1)
    }

    fn move_selection(&mut self, step: isize) {
        let n = self.rows.len() as isize;
        if n == 0 {
            return;
        }
        let start = (self.selected as isize + step).rem_euclid(n) as usize;
        self.selected = self.first_selectable_from(start, step);
        self.col = self
            .col
            .min(self.tile_count(self.selected).saturating_sub(1));
    }

    /// Moves the selection by about as many rows as fit, stopping at the ends.
    fn move_page(&mut self, down: bool) {
        let page = (self.rows_view().0 - ROW_H).max(ROW_H);
        let (top, _) = self.row_span(self.selected);
        let near = |i: &usize| (self.row_span(*i).0 - top).abs() <= page;
        let ahead: Vec<usize> = if down {
            (self.selected + 1..self.rows.len()).collect()
        } else {
            (0..self.selected).rev().collect()
        };
        let mut ahead = ahead.into_iter().filter(|i| self.selectable(*i));
        let Some(first) = ahead.next() else { return };
        self.selected = ahead.take_while(near).last().unwrap_or(first);
        self.col = self
            .col
            .min(self.tile_count(self.selected).saturating_sub(1));
    }

    fn content_height(&self) -> f32 {
        let headers = self.rows.iter().filter(|r| r.header.is_some()).count() as f32;
        let rows: f32 = self.rows.iter().map(|r| r.kind.height()).sum();
        PAD + SEARCH_H
            + PAD
            + headers * HEADER_H
            + rows
            + PAD
            + self.pins_h()
            + footer_h(self.footer.len())
    }

    /// The pin strip shows in the full and apps menus while nothing is typed.
    fn pins_shown(&self) -> bool {
        matches!(self.section, MenuSection::Full | MenuSection::Apps)
            && self.query.is_empty()
            && !self.bar_pins.is_empty()
    }

    fn pin_cols(&self) -> usize {
        (((self.width_dips - 2.0 * PAD) / PIN_CELL).floor() as usize).max(1)
    }

    fn pin_rows_total(&self) -> usize {
        self.bar_pins.len().div_ceil(self.pin_cols())
    }

    fn pins_h(&self) -> f32 {
        if self.pins_shown() {
            self.pin_rows_total().min(PIN_ROWS) as f32 * PIN_CELL + 9.0
        } else {
            0.0
        }
    }

    /// How much of the rows fits, and how far they can scroll.
    fn rows_view(&self) -> (f32, f32) {
        let h = self.size_px.1 as f32 / self.scale();
        let view = (h - footer_h(self.footer.len()) - self.pins_h() - ROWS_TOP).max(0.0);
        let over = self.content_height() - h;
        // Less than a pixel over is rounding, not a hidden row.
        (view, if over < 1.0 { 0.0 } else { over })
    }

    /// Where row `i` starts (its heading, if any) and ends, unscrolled.
    fn row_span(&self, i: usize) -> (f32, f32) {
        let header = |r: &Row| if r.header.is_some() { HEADER_H } else { 0.0 };
        let mut y = 0.0;
        for r in self.rows.iter().take(i) {
            y += header(r) + r.kind.height();
        }
        let end = self
            .rows
            .get(i)
            .map_or(y, |r| y + header(r) + r.kind.height());
        (y, end)
    }

    /// Keeps the scroll position valid, and a newly selected row in view.
    fn settle_scroll(&mut self) {
        let (view, max) = self.rows_view();
        if std::mem::replace(&mut self.scrolled_to, self.selected) != self.selected {
            let (top, end) = self.row_span(self.selected);
            // Notes above the first row that can be selected come along.
            let first = (0..self.selected).all(|i| !self.selectable(i));
            let top = if first { 0.0 } else { top };
            self.coast.stop();
            self.scroll = self.scroll.max(end + PAD - view).min(top);
        }
        self.scroll = self.scroll.clamp(0.0, max);
    }

    /// Scrolls the rows by `by`. True if they moved.
    fn scroll_rows(&mut self, by: f32) -> bool {
        let want = self.scroll + by;
        let to = want.clamp(0.0, self.rows_view().1);
        if to != want {
            self.coast.stop(); // at the end
        }
        let by = to - std::mem::replace(&mut self.scroll, to);
        if by == 0.0 {
            return false;
        }
        // Another row is under the pointer now.
        for r in &mut self.row_rects {
            r.y -= by;
        }
        self.hover = self.pointer().and_then(|(x, y)| self.hit(x, y));
        true
    }

    /// Where the pointer is in the menu (DIPs), if it is on it.
    fn pointer(&self) -> Option<(f32, f32)> {
        let pt = util::pointer();
        let (x, y) = (pt.x - self.pos.0, pt.y - self.pos.1);
        let inside = x >= 0 && x < self.size_px.0 && y >= 0 && y < self.size_px.1;
        let s = self.scale();
        inside.then_some((x as f32 / s, y as f32 / s))
    }

    /// Scrolls the pin strip by `rows`. True if it moved.
    fn scroll_pins(&mut self, rows: i32) -> bool {
        let max = self.pin_rows_total().saturating_sub(PIN_ROWS);
        let next = (self.pin_scroll as i32 + rows).clamp(0, max as i32) as usize;
        let moved = next != self.pin_scroll;
        self.pin_scroll = next;
        moved
    }

    /// Open windows of each mirrored pin's app (most recent first).
    fn pin_running(&self) -> Vec<Vec<isize>> {
        let all = crate::winlist::windows();
        crate::appgroup::build(&all, &all, &self.bar_pins, true).pinned
    }

    fn pin_at(&self, x: f32, y: f32) -> Option<usize> {
        self.pin_rects
            .iter()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, i)| *i)
    }

    fn on_cmd(&self, x: f32, y: f32) -> bool {
        self.cmd_rect.is_some_and(|r| r.contains(x, y))
    }

    /// Sizes and positions the window for the current rows. Returns true if the size changed.
    fn layout(&mut self) -> bool {
        let s = self.scale();
        let w = (self.width_dips * s).round() as i32;
        let max_h = ((self.work.bottom - self.work.top) as f32 * 0.85) as i32;
        let mut h = ((self.content_height() * s).round() as i32).min(max_h);
        let gap = (12.0 * s) as i32;
        let (x, y) = if !self.keep_top && self.query.is_empty() {
            let (at, above, work) = (self.anchor, self.above, self.work);
            let beside = *self.beside.get_or_insert_with(|| {
                let (_, y) = place_at(at, (w, h), above, false, &work, gap);
                at.y >= y && at.y < y + h
            });
            place_at(at, (w, h), above, beside, &work, gap)
        } else {
            // The search box stays where it is, whatever it finds: what
            // doesn't fit below it scrolls.
            let least = (LEAST_H * s) as i32;
            let (y, fits) = grow_down(self.pos.1, h, self.work.bottom - gap, least);
            h = fits;
            (self.pos.0, y)
        };
        self.pos = (x, y);
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
        let changed = self.size_px != (w, h);
        self.size_px = (w, h);
        changed
    }

    fn render(&mut self) -> bool {
        self.settle_scroll();
        let (scroll, (rows_view, rows_max)) = (self.scroll, self.rows_view());
        let (wp, hp) = self.size_px;
        if self.surface.is_none() {
            match Surface::panel(self.hwnd, wp as u32, hp as u32) {
                Ok(s) => self.surface = Some(s),
                Err(e) => {
                    tracing::error!("menu surface failed: {e}");
                    return true;
                }
            }
        } else if let Some(s) = self.surface.as_mut() {
            if let Err(e) = s.resize(wp as u32, hp as u32) {
                tracing::error!("menu resize failed: {e}");
            }
        }
        let s = self.scale();
        let (w, h) = (wp as f32 / s, hp as f32 / s);
        let theme = self.theme;
        let panel = if theme.dark {
            Rgba::hex(0x202020, 0.80)
        } else {
            Rgba::hex(0xF7F7F7, 0.82)
        };
        let panel = crate::panel::fill(panel, theme.dark);
        let field = if theme.dark {
            Rgba::hex(0xFFFFFF, 0.06)
        } else {
            Rgba::hex(0xFFFFFF, 0.75)
        };
        let mut rects = Vec::with_capacity(self.rows.len());
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let rows = &self.rows;
        let query = &self.query;
        let (selected, col, hover, caret_on, section) = (
            self.selected,
            self.col,
            self.hover,
            self.caret_on,
            self.section,
        );
        let (footer, footer_hover, confirm) = (&self.footer, self.footer_hover, &self.confirm);
        let has_popup = !self.popup.is_empty();
        let fh = footer_h(footer.len());
        let ph = self.pins_h();
        let pins_shown = self.pins_shown();
        let (bar_pins, pin_cols, pin_scroll, pin_hover, cmd_hover) = (
            &self.bar_pins,
            self.pin_cols(),
            self.pin_scroll,
            self.pin_hover,
            self.cmd_hover,
        );
        let pin_total_rows = self.pin_rows_total();
        let pin_running = if pins_shown {
            self.pin_running()
        } else {
            Vec::new()
        };
        let active = crate::winlist::active();
        let mut frects = Vec::new();
        let mut prects = Vec::new();
        let mut cmd_rect = None;
        let ok = surface.draw(self.dpi as f32, |p| {
            p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 8.0, panel);
            p.stroke_round_rect(RectF::new(0.0, 0.0, w, h), 8.0, theme.bar_border, 1.0);

            // Search box.
            let sb = RectF::new(PAD, PAD, w - 2.0 * PAD, SEARCH_H);
            p.fill_round_rect(sb, 6.0, field);
            p.fill_round_rect(
                RectF::new(sb.x + 6.0, sb.y + sb.h - 2.0, sb.w - 12.0, 2.0),
                1.0,
                theme.accent,
            );
            let text_r = RectF::new(sb.x + 14.0, sb.y, sb.w - 28.0, sb.h);
            if query.is_empty() {
                let hint = match section {
                    MenuSection::Windows => "Search open windows",
                    MenuSection::QuickSettings => "Quick settings",
                    MenuSection::Layout => "Arrange a window",
                    MenuSection::Apps => "Search apps and commands",
                    MenuSection::Clipboard => "Search clipboard history",
                    _ => "Search windows, apps and commands",
                };
                p.text(hint, text_r, 14.0, 400, false, theme.text_dim);
            }
            crate::textbox::draw(
                p,
                query,
                text_r,
                &crate::textbox::Style {
                    size: 14.0,
                    weight: 400,
                    text: theme.text,
                    selection: crate::textbox::selection_color(theme.accent),
                    caret: caret_on.then_some(theme.text),
                },
            );

            let mut y = ROWS_TOP - scroll;
            p.push_clip(RectF::new(0.0, ROWS_TOP, w, rows_view));
            for (i, row) in rows.iter().enumerate() {
                if let Some(hdr) = row.header {
                    p.text(
                        hdr,
                        RectF::new(PAD + 10.0, y, w - 2.0 * PAD, HEADER_H),
                        11.5,
                        600,
                        false,
                        theme.text_dim,
                    );
                    y += HEADER_H;
                }
                let r = RectF::new(PAD, y, w - 2.0 * PAD, row.kind.height());
                rects.push(r);
                y += r.h;
                if r.y > h || y < ROWS_TOP {
                    continue;
                }
                match &row.kind {
                    Kind::Slider(id, value) => {
                        draw_slider(p, &theme, r, *id, &row.title, *value, i == selected);
                        continue;
                    }
                    Kind::NowPlaying(np) => {
                        let parts = now_parts(r);
                        let play = crate::media::play_glyph(np.playing);
                        let glyphs = [None, Some('\u{E892}'), Some(play), Some('\u{E893}')];
                        for (c, (part, glyph)) in parts.iter().zip(glyphs).enumerate() {
                            // Buttons are drawn smaller than the area they answer to.
                            let part = if c == 0 { *part } else { part.inset(3.0, 3.0) };
                            let picked = i == selected && c == col;
                            let hovered = picked || hover == Some((i, c));
                            // The pause button stands out while its app plays.
                            let lit = c == 2 && np.playing;
                            if lit {
                                let a = if hovered { 0.8 } else { 1.0 };
                                p.fill_round_rect(part, 6.0, theme.accent.with_alpha(a));
                            } else if hovered {
                                p.fill_round_rect(part, 6.0, theme.hover);
                            }
                            if picked {
                                let ring = if lit { theme.text } else { theme.accent };
                                p.stroke_round_rect(part, 6.0, ring, 1.5);
                            }
                            if let Some(g) = glyph {
                                let fg = if lit { on_accent(&theme) } else { theme.text };
                                p.glyph(g, part, 12.0, fg);
                            }
                        }
                        let art = RectF::new(r.x + 8.0, r.y + 6.0, r.h - 12.0, r.h - 12.0);
                        crate::media::draw_art(p, art, np.art_version, &theme);
                        let tx = art.x + art.w + 12.0;
                        let tw = parts[0].x + parts[0].w - 4.0 - tx;
                        p.text(
                            &np.title,
                            RectF::new(tx, r.y + 7.0, tw, 20.0),
                            13.0,
                            600,
                            false,
                            theme.text,
                        );
                        let (state, state_c) = if np.playing {
                            ("Playing", theme.accent)
                        } else {
                            ("Paused", theme.text_dim)
                        };
                        let line = RectF::new(tx, r.y + 26.0, tw, 18.0);
                        p.text(state, line, 11.5, 400, false, state_c);
                        if !np.artist.is_empty() {
                            let sw = p.measure(state, 11.5, 400).min(tw);
                            p.text(
                                &format!(" · {}", np.artist),
                                RectF::new(tx + sw, line.y, tw - sw, line.h),
                                11.5,
                                400,
                                false,
                                theme.text_dim,
                            );
                        }
                        continue;
                    }
                    Kind::Tiles(tiles) => {
                        let sel = (i == selected).then_some(col);
                        let hov = hover.filter(|(hr, _)| *hr == i).map(|(_, c)| c);
                        draw_tiles(p, &theme, r, tiles, sel, hov);
                        continue;
                    }
                    Kind::Sound(tiles) => {
                        let sel = (i == selected).then_some(col);
                        let hov = hover.filter(|(hr, _)| *hr == i).map(|(_, c)| c);
                        draw_sound(p, &theme, r, tiles, sel, hov);
                        continue;
                    }
                    _ => {}
                }
                let is_note = matches!(row.kind, Kind::Note);
                if !is_note && i == selected {
                    p.fill_round_rect(r, 6.0, theme.hover);
                    p.fill_round_rect(
                        RectF::new(r.x, r.y + 10.0, 3.0, r.h - 20.0),
                        1.5,
                        theme.accent,
                    );
                } else if !is_note && hover.is_some_and(|(row, _)| row == i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                }
                let icon = 20.0;
                let ix = r.x + 12.0;
                let iy = r.y + (r.h - icon) / 2.0;
                let bmp = match &row.kind {
                    Kind::Window(hw) => {
                        crate::icons::for_window(util::isize_to_hwnd(*hw), p.px(icon))
                    }
                    Kind::App(a) => crate::icons::for_target(&a.target, true, p.px(icon)),
                    Kind::Found(crate::find::Found::File { path, .. }) => {
                        crate::icons::for_target(path, true, p.px(icon))
                    }
                    Kind::Found(crate::find::Found::Tab { hwnd, .. }) => {
                        crate::icons::for_window(util::isize_to_hwnd(*hwnd), p.px(icon))
                    }
                    _ => None,
                };
                match (&row.kind, bmp) {
                    (_, Some(b)) => p.bitmap(&b, RectF::new(ix, iy, icon, icon), 1.0),
                    (Kind::Command(_), None) => {
                        p.stroke_circle(ix + icon / 2.0, iy + icon / 2.0, 7.0, theme.text_dim, 1.5);
                        p.fill_circle(ix + icon / 2.0, iy + icon / 2.0, 2.5, theme.text_dim);
                    }
                    (Kind::Note, None) => {}
                    (Kind::Battery(b), None) => {
                        let c = b.color(&theme, theme.text);
                        p.glyph(b.glyph(), RectF::new(ix, iy, icon, icon), 16.0, c)
                    }
                    (Kind::Clip(i), None) => {
                        let image = crate::clipboard::is_image(*i);
                        let g = if image { '\u{EB9F}' } else { '\u{E77F}' };
                        p.glyph(g, RectF::new(ix, iy, icon, icon), 15.0, theme.text)
                    }
                    (Kind::Snippet(_), None) => p.glyph(
                        '\u{E718}',
                        RectF::new(ix, iy, icon, icon),
                        15.0,
                        theme.accent,
                    ),
                    (Kind::Found(f), None) => {
                        p.glyph(f.glyph(), RectF::new(ix, iy, icon, icon), 15.0, theme.text)
                    }
                    (_, None) => p.fill_round_rect(
                        RectF::new(ix, iy, icon, icon),
                        4.0,
                        theme.text_dim.with_alpha(0.3),
                    ),
                }
                let tx = if is_note {
                    r.x + 12.0
                } else {
                    ix + icon + 12.0
                };
                let prompt = match row.kind {
                    Kind::Command(c) => command_item(c).and_then(|it| {
                        confirm
                            .remaining(crate::footer::key(it))
                            .map(|n| crate::footer::prompt(it.label(), n))
                    }),
                    _ => None,
                };
                let subtitle = prompt.as_deref().unwrap_or(&row.subtitle);
                let sub_w = if subtitle.is_empty() {
                    0.0
                } else {
                    (p.measure(subtitle, 11.5, 400) + 8.0).min(
                        if prompt.is_some() || matches!(row.kind, Kind::Battery(_)) {
                            220.0
                        } else {
                            140.0
                        },
                    )
                };
                let gap = if sub_w > 0.0 { 12.0 } else { 0.0 };
                // A window's row ends with room for its X.
                let end = if matches!(row.kind, Kind::Window(_)) {
                    let x = close_rect(r);
                    match hover {
                        Some((row, 1)) if row == i => {
                            p.fill_round_rect(x, 4.0, Rgba::hex(0xC42B1C, 1.0));
                            p.glyph('\u{E8BB}', x, 10.0, Rgba::hex(0xFFFFFF, 1.0));
                        }
                        Some((row, _)) if row == i => p.glyph('\u{E8BB}', x, 10.0, theme.text),
                        _ => {}
                    }
                    x.x - 6.0
                } else {
                    r.x + r.w - 12.0
                };
                let title_r = RectF::new(tx, r.y, end - sub_w - gap - tx, r.h);
                p.text(
                    &row.title,
                    title_r,
                    13.0,
                    400,
                    false,
                    if is_note { theme.text_dim } else { theme.text },
                );
                if sub_w > 0.0 {
                    let sr = RectF::new(end - sub_w, r.y, sub_w, r.h);
                    p.text(
                        subtitle,
                        sr,
                        11.5,
                        if prompt.is_some() { 600 } else { 400 },
                        false,
                        match &row.kind {
                            _ if prompt.is_some() => theme.text,
                            Kind::Battery(b) => b.color(&theme, theme.text_dim),
                            _ => theme.text_dim,
                        },
                    );
                }
            }
            p.pop_clip();
            p.scroll_thumb(
                RectF::new(w - 5.0, ROWS_TOP, 3.0, rows_view),
                scroll,
                rows_view,
                rows_view + rows_max,
                theme.text_dim.with_alpha(0.6),
            );

            // The bar's pins, in a strip above the footer.
            if pins_shown {
                let top = h - fh - ph;
                p.fill_round_rect(
                    RectF::new(PAD, top, w - 2.0 * PAD, 1.0),
                    0.0,
                    theme.bar_border,
                );
                let grid_w = pin_cols as f32 * PIN_CELL;
                let x0 = (w - grid_w) / 2.0;
                let y0 = top + 5.0;
                let first = pin_scroll * pin_cols;
                let last = (first + PIN_ROWS * pin_cols).min(bar_pins.len());
                for (n, i) in (first..last).enumerate() {
                    let pin = &bar_pins[i];
                    let r = RectF::new(
                        x0 + (n % pin_cols) as f32 * PIN_CELL + 2.0,
                        y0 + (n / pin_cols) as f32 * PIN_CELL + 2.0,
                        PIN_CELL - 4.0,
                        PIN_CELL - 4.0,
                    );
                    let running = pin_running.get(i).map(Vec::as_slice).unwrap_or(&[]);
                    let in_front = active.is_some_and(|a| running.contains(&(a.0 as isize)));
                    if pin_hover == Some(i) {
                        p.fill_round_rect(r, 6.0, theme.hover);
                    } else if in_front {
                        p.fill_round_rect(r, 6.0, theme.hover.fade(0.6));
                    }
                    crate::badges::draw_attention(p, r, running);
                    let ir = RectF::new(
                        r.x + (r.w - 24.0) / 2.0,
                        r.y + (r.h - 24.0) / 2.0,
                        24.0,
                        24.0,
                    );
                    if pin.group {
                        p.glyph('\u{E8B7}', ir, 20.0, theme.text);
                    } else {
                        match crate::icons::for_target(&pin.target, true, p.px(ir.w)) {
                            Some(b) => p.bitmap(&b, ir, 1.0),
                            None => p.glyph('\u{E8A7}', ir, 18.0, theme.text),
                        }
                    }
                    if !running.is_empty() {
                        crate::badges::draw(p, ir, running, panel);
                        // Window dots under the icon, as on the bar.
                        let n = running.len();
                        let color = if in_front {
                            theme.accent
                        } else {
                            theme.text_dim
                        };
                        let (dot, gap) = (3.0f32, 2.5f32);
                        if n == 1 {
                            let pw = if in_front { 12.0 } else { 6.0 };
                            p.fill_round_rect(
                                RectF::new(r.x + (r.w - pw) / 2.0, r.y + r.h - 4.0, pw, 3.0),
                                1.5,
                                color,
                            );
                        } else {
                            let dots = n.min(4);
                            let extra = if n > 4 { gap + 6.0 } else { 0.0 };
                            let total = dots as f32 * dot + (dots - 1) as f32 * gap + extra;
                            let mut x = r.x + (r.w - total) / 2.0;
                            for _ in 0..dots {
                                p.fill_round_rect(
                                    RectF::new(x, r.y + r.h - 4.0, dot, dot),
                                    dot / 2.0,
                                    color,
                                );
                                x += dot + gap;
                            }
                            if n > 4 {
                                p.fill_round_rect(
                                    RectF::new(x, r.y + r.h - 4.0, 6.0, dot),
                                    dot / 2.0,
                                    color,
                                );
                            }
                        }
                    }
                    prects.push((r, i));
                }
                // A thin scroll bar when not every pin fits.
                if pin_total_rows > PIN_ROWS {
                    let track_h = PIN_ROWS as f32 * PIN_CELL - 8.0;
                    let thumb_h = (track_h * PIN_ROWS as f32 / pin_total_rows as f32).max(12.0);
                    let span = (pin_total_rows - PIN_ROWS) as f32;
                    let ty = y0 + 4.0 + (track_h - thumb_h) * pin_scroll as f32 / span;
                    p.fill_round_rect(
                        RectF::new(w - PAD - 3.0, ty, 3.0, thumb_h),
                        1.5,
                        theme.text_dim.with_alpha(0.6),
                    );
                }
            }

            // The bottom row: the commands button, then lock, restart, quit...
            {
                let top = h - fh;
                p.fill_round_rect(
                    RectF::new(PAD, top, w - 2.0 * PAD, 1.0),
                    0.0,
                    theme.bar_border,
                );
                let area = RectF::new(PAD, top + 1.0, w - 2.0 * PAD, fh - 1.0 - PAD / 2.0);
                let cell = (area.h - 8.0).clamp(26.0, 36.0);
                let mut label_x = area.x + 4.0;
                if has_popup {
                    let cr = RectF::new(area.x + 2.0, area.y + (area.h - cell) / 2.0, cell, cell);
                    if cmd_hover {
                        p.fill_round_rect(cr, 6.0, theme.hover);
                    }
                    p.glyph(crate::footer::MENU_GLYPH, cr, 14.0, theme.text);
                    cmd_rect = Some(cr);
                    label_x = cr.x + cr.w + 8.0;
                }
                frects = crate::footer::draw(
                    p,
                    area,
                    footer,
                    footer_hover,
                    confirm,
                    &theme,
                    label_x,
                    None,
                )
                .0;
                // Name of the hovered pin or button, where the footer shows labels.
                let hovered = if cmd_hover && has_popup {
                    Some("Commands".to_string())
                } else {
                    pin_hover
                        .and_then(|i| bar_pins.get(i))
                        .map(|p| p.name.clone())
                };
                if let (Some(name), None) = (hovered, footer_hover) {
                    let left_of = frects.first().map_or(area.x + area.w, |(r, _)| r.x);
                    p.text(
                        &name,
                        RectF::new(label_x, area.y, (left_of - label_x - 8.0).max(0.0), area.h),
                        12.0,
                        400,
                        false,
                        theme.text_dim,
                    );
                }
            }
        });
        self.row_rects = rects;
        self.footer_rects = frects;
        self.pin_rects = prects;
        self.cmd_rect = cmd_rect;
        ok
    }

    fn hit_row(&self, x: f32, y: f32) -> Option<usize> {
        if self.footer_at(x, y).is_some()
            || y < ROWS_TOP
            || y >= self.size_px.1 as f32 / self.scale()
                - footer_h(self.footer.len())
                - self.pins_h()
        {
            return None;
        }
        self.row_rects
            .iter()
            .position(|r| r.contains(x, y))
            .filter(|i| self.selectable(*i))
    }

    fn footer_at(&self, x: f32, y: f32) -> Option<crate::footer::Item> {
        self.footer_rects
            .iter()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, it)| *it)
    }

    /// What a click at a point is on.
    fn target(&self, x: f32, y: f32) -> Option<Target> {
        if self.on_cmd(x, y) {
            return Some(Target::Commands);
        }
        if let Some(i) = self.pin_at(x, y) {
            return Some(Target::Pin(i));
        }
        if let Some(it) = self.footer_at(x, y) {
            return Some(Target::Footer(it));
        }
        let (i, c) = self.hit(x, y)?;
        let r = &self.rows[i];
        let title = match &r.kind {
            // These rows have no title of their own.
            Kind::Tiles(t) | Kind::Sound(t) => &t.get(c)?.label,
            _ => &r.title,
        };
        Some(Target::Row(title.clone(), r.subtitle.clone(), c))
    }

    /// Row and tile under a point. The X of a window's row is its tile 1, other
    /// rows report tile 0.
    fn hit(&self, x: f32, y: f32) -> Option<(usize, usize)> {
        let i = self.hit_row(x, y)?;
        match &self.rows[i].kind {
            Kind::Tiles(t) => tile_rects(self.row_rects[i], t.len())
                .iter()
                .position(|r| r.contains(x, y))
                .map(|c| (i, c)),
            Kind::Sound(t) => sound_rects(self.row_rects[i], t)
                .iter()
                .position(|r| r.contains(x, y))
                .map(|c| (i, c)),
            Kind::NowPlaying(_) => now_parts(self.row_rects[i])
                .iter()
                .position(|r| r.contains(x, y))
                .map(|c| (i, c)),
            Kind::Window(_) => {
                let on_x = close_rect(self.row_rects[i]).contains(x, y);
                Some((i, on_x as usize))
            }
            _ => Some((i, 0)),
        }
    }

    /// Sets a slider to `value` and applies it.
    fn set_slider(&mut self, row: usize, value: u32) {
        let value = value.min(100);
        let Some(Kind::Slider(id, v)) = self.rows.get_mut(row).map(|r| &mut r.kind) else {
            return;
        };
        if *v == value {
            return;
        }
        *v = value;
        match *id {
            SliderId::Volume => crate::audio::set_master(value),
            SliderId::App(id) => {
                quick_app(id, |a| a.set_volume(value as f32 / 100.0));
            }
            SliderId::Brightness(mon) => system::set_brightness(self.main, mon, value),
        }
    }

    fn nudge_slider(&mut self, row: usize, delta: i32) -> bool {
        if let Some(Kind::Slider(_, v)) = self.rows.get(row).map(|r| &r.kind) {
            let nv = (*v as i32 + delta).clamp(0, 100) as u32;
            self.set_slider(row, nv);
            true
        } else {
            false
        }
    }

    /// Slider value at x (DIPs) for a slider row.
    fn slider_value_at(&self, row: usize, x: f32) -> Option<u32> {
        let r = *self.row_rects.get(row)?;
        let t = slider_track(r);
        Some((((x - t.x) / t.w).clamp(0.0, 1.0) * 100.0).round() as u32)
    }
}

/// One row for each battery.
fn battery_rows() -> Vec<Row> {
    crate::battery::all()
        .into_iter()
        .map(|b| Row {
            title: b.name.clone(),
            subtitle: b.status(),
            header: None,
            score: 0,
            kind: Kind::Battery(b),
        })
        .collect()
}

impl Row {
    fn note(text: &str) -> Row {
        Row {
            kind: Kind::Note,
            title: text.into(),
            subtitle: String::new(),
            header: None,
            score: 0,
        }
    }

    /// A slider row, or a note when the value cannot be read.
    fn slider(id: SliderId, label: &str, value: Option<u32>) -> Row {
        match value {
            Some(v) => Row {
                kind: Kind::Slider(id, v),
                title: label.into(),
                subtitle: String::new(),
                header: None,
                score: 0,
            },
            None => Row::note(&format!("{label}: not available")),
        }
    }

    fn now_playing(np: crate::media::NowPlaying) -> Row {
        Row {
            title: np.title.clone(),
            subtitle: np.artist.clone(),
            kind: Kind::NowPlaying(np),
            header: None,
            score: 0,
        }
    }

    fn tiles(tiles: Vec<Tile>) -> Row {
        Row {
            kind: Kind::Tiles(tiles),
            title: String::new(),
            subtitle: String::new(),
            header: None,
            score: 0,
        }
    }
}

/// The rows under the volume slider: each app's media, then the sound tiles.
/// With no media to control, the tiles have buttons that press the media keys.
fn sound_rows(media: Vec<crate::media::NowPlaying>) -> Vec<Row> {
    let mut tiles = vec![tile(TileId::Mute, "Mute", system::muted())];
    if media.is_empty() {
        tiles.extend([
            tile(TileId::Previous, "Previous", false),
            tile(TileId::PlayPause, "Play / pause", false),
            tile(TileId::Next, "Next", false),
        ]);
    }
    tiles.push(tile(TileId::Mixer, "Mixer", false));
    let mut rows: Vec<Row> = media.into_iter().map(Row::now_playing).collect();
    rows.push(Row {
        kind: Kind::Sound(tiles),
        ..Row::tiles(Vec::new())
    });
    rows
}

/// Search results, best first, with what is opened often moved up.
fn by_habit(mut found: Vec<(u32, crate::find::Found)>) -> Vec<(u32, crate::find::Found)> {
    for (s, f) in &mut found {
        *s += f.boost();
    }
    found.sort_by_key(|x| std::cmp::Reverse(x.0));
    found
}

/// Most rows under "Best matches".
const BEST: usize = 4;
/// The heading of a sum's result.
const ANSWER: &str = "Answer (Enter copies)";

/// Moves the rows that fit best to the top, under a heading of their own, if
/// there is more than one group. An answer stays above them.
fn best_first(rows: Vec<Row>) -> Vec<Row> {
    let answers = rows.iter().take_while(|r| r.header == Some(ANSWER)).count();
    let mut out = rows;
    let mut rest = out.split_off(answers);
    if rest.iter().filter(|r| r.header.is_some()).count() < 2 {
        out.append(&mut rest);
        return out;
    }
    let scores: Vec<u32> = rest.iter().map(|r| r.score).collect();
    let mut best = rank::best(&scores, BEST);
    best.retain(|&i| rest[i].score > 0); // not "Loading apps…"
    for (n, &i) in best.iter().enumerate() {
        let mut row = rest[i].clone();
        row.header = (n == 0).then_some("Best matches");
        out.push(row);
    }
    // A group whose first row went up gives its heading to the next one.
    let mut heading = None;
    for (i, mut row) in rest.into_iter().enumerate() {
        if row.header.is_some() {
            heading = row.header;
        }
        if !best.contains(&i) {
            row.header = heading.take();
            out.push(row);
        }
    }
    out
}

/// Reorders the full menu's groups (each starts at a row with a header) to
/// match `order`; groups not listed are left out.
fn order_groups(rows: Vec<Row>, order: &[String]) -> Vec<Row> {
    let key = |h: &str| match h {
        "Windows" => "windows",
        "Quick settings" => "quick",
        "Pinned" | "Apps" => "apps",
        "Commands" => "commands",
        "Settings" | "Browser tabs" | "Files" => "search",
        "Desktops" => "desktops",
        ANSWER => "answer",
        _ => "",
    };
    let mut groups: Vec<(&'static str, Vec<Row>)> = Vec::new();
    for r in rows {
        match (r.header, groups.last_mut()) {
            (Some(h), _) => groups.push((key(h), vec![r])),
            (None, Some(g)) => g.1.push(r),
            (None, None) => groups.push(("", vec![r])),
        }
    }
    // A calculator answer always comes first.
    let mut out = Vec::new();
    for (k, g) in groups.iter_mut() {
        if *k == "answer" {
            out.append(g);
        }
    }
    for want in order {
        for (k, g) in groups.iter_mut() {
            if *k == want.as_str() {
                out.append(g);
            }
        }
    }
    out
}

fn window_title(h: HWND) -> String {
    let t = crate::util::window_text(h);
    if t.is_empty() {
        "the window".into()
    } else {
        format!("“{t}”")
    }
}

fn draw_slider(
    p: &Painter,
    theme: &Theme,
    r: RectF,
    id: SliderId,
    label: &str,
    value: u32,
    selected: bool,
) {
    if selected {
        p.fill_round_rect(r, 6.0, theme.hover);
    }
    let glyph = match id {
        SliderId::Volume if system::muted() => '\u{E74F}',
        SliderId::Volume => '\u{E767}',
        SliderId::App(_) => '\u{E767}',
        SliderId::Brightness(_) => '\u{E706}',
    };
    let gr = RectF::new(r.x + 10.0, r.y, 24.0, r.h);
    let app = match id {
        SliderId::App(id) => quick_app(id, |a| (a.exe.clone(), a.muted(), a.audible())),
        _ => None,
    };
    match app {
        Some((exe, muted, playing)) => {
            let ir = RectF::new(gr.x + 2.0, r.y + (r.h - 20.0) / 2.0, 20.0, 20.0);
            match exe.and_then(|e| crate::icons::for_target(&e, true, p.px(ir.w))) {
                Some(b) => p.bitmap(&b, ir, if muted { 0.45 } else { 1.0 }),
                None => p.glyph('\u{E7F3}', ir, 15.0, theme.text),
            }
            if muted {
                // Muted: a small crossed speaker over the icon's corner.
                let br = RectF::new(ir.x + 9.0, ir.y + 9.0, 14.0, 14.0);
                p.fill_circle(
                    br.x + 7.0,
                    br.y + 7.0,
                    7.5,
                    if theme.dark {
                        Rgba::hex(0x2B2B2B, 1.0)
                    } else {
                        Rgba::hex(0xF3F3F3, 1.0)
                    },
                );
                p.glyph('\u{E74F}', br, 10.0, theme.text);
            } else if playing {
                p.fill_circle(ir.x + ir.w, ir.y + ir.h, 3.0, theme.accent);
            }
        }
        None => p.glyph(glyph, gr, 16.0, theme.text),
    }
    p.text(
        label,
        RectF::new(r.x + 42.0, r.y, 100.0, r.h),
        13.0,
        400,
        false,
        theme.text,
    );
    let t = slider_track(r);
    let fill = t.w * value as f32 / 100.0;
    p.fill_round_rect(t, 2.0, theme.text_dim.with_alpha(0.35));
    let muted = match id {
        SliderId::App(id) => quick_app(id, |a| a.muted()).unwrap_or(false),
        SliderId::Volume => system::muted(),
        SliderId::Brightness(_) => false,
    };
    let tint = if muted { theme.text_dim } else { theme.accent };
    p.fill_round_rect(RectF::new(t.x, t.y, fill, t.h), 2.0, tint);
    let cx = t.x + fill;
    let cy = t.y + t.h / 2.0;
    p.fill_circle(
        cx,
        cy,
        9.0,
        if theme.dark {
            Rgba::hex(0x454545, 1.0)
        } else {
            Rgba::hex(0xFFFFFF, 1.0)
        },
    );
    p.fill_circle(cx, cy, if selected { 6.0 } else { 5.0 }, tint);
    p.text(
        &value.to_string(),
        RectF::new(r.x + r.w - 44.0, r.y, 36.0, r.h),
        12.5,
        400,
        true,
        theme.text_dim,
    );
}

/// Text and icons on an accent-colored button.
fn on_accent(theme: &Theme) -> Rgba {
    if theme.dark {
        Rgba::hex(0x000000, 0.9)
    } else {
        Rgba::hex(0xFFFFFF, 1.0)
    }
}

/// Draws a tile's background; returns the color for what goes on it.
fn tile_back(
    p: &Painter,
    theme: &Theme,
    r: RectF,
    active: bool,
    selected: bool,
    hovered: bool,
) -> Rgba {
    let bg = if active {
        theme.accent
    } else if selected || hovered {
        theme.hover
    } else {
        theme.text.with_alpha(if theme.dark { 0.06 } else { 0.05 })
    };
    p.fill_round_rect(r, 6.0, bg);
    if selected {
        p.stroke_round_rect(r, 6.0, theme.accent, 1.5);
    }
    if active {
        on_accent(theme)
    } else {
        theme.text
    }
}

/// The sound row: icon and label side by side, the media keys as dimmed icons
/// (no player says whether it plays).
fn draw_sound(
    p: &Painter,
    theme: &Theme,
    r: RectF,
    tiles: &[Tile],
    selected: Option<usize>,
    hover: Option<usize>,
) {
    for (c, (t, tr)) in tiles.iter().zip(sound_rects(r, tiles)).enumerate() {
        let (sel, hov) = (selected == Some(c), hover == Some(c));
        let fg = tile_back(p, theme, tr, t.active, sel, hov);
        if t.id.is_media_key() {
            let fg = if sel || hov { fg } else { theme.text_dim };
            p.glyph(t.id.glyph(), tr, 12.0, fg);
            continue;
        }
        let (icon, gap) = (18.0, 8.0);
        let label = p.measure(&t.label, 11.5, 400).ceil() + 1.0;
        let x = tr.x + ((tr.w - icon - gap - label) / 2.0).max(4.0);
        p.glyph(t.id.glyph(), RectF::new(x, tr.y, icon, tr.h), 14.0, fg);
        let tx = x + icon + gap;
        let room = (tr.x + tr.w - tx).min(label);
        p.text(
            &t.label,
            RectF::new(tx, tr.y, room, tr.h),
            11.5,
            400,
            false,
            fg,
        );
    }
}

fn draw_tiles(
    p: &Painter,
    theme: &Theme,
    r: RectF,
    tiles: &[Tile],
    selected: Option<usize>,
    hover: Option<usize>,
) {
    for (c, (t, tr)) in tiles.iter().zip(tile_rects(r, tiles.len())).enumerate() {
        let fg = tile_back(
            p,
            theme,
            tr,
            t.active,
            selected == Some(c),
            hover == Some(c),
        );
        let icon_r = RectF::new(tr.x, tr.y + 6.0, tr.w, 26.0);
        if let Some(f) = t.preview {
            draw_preview(p, icon_r, f, fg);
        } else {
            p.glyph(t.id.glyph(), icon_r, 16.0, fg);
        }
        p.text(
            &t.label,
            RectF::new(tr.x + 4.0, tr.y + tr.h - 26.0, tr.w - 8.0, 20.0),
            11.5,
            400,
            true,
            fg,
        );
    }
}

/// A tiny screen with the snap region filled in.
fn draw_preview(p: &Painter, r: RectF, f: layout::Frac, c: Rgba) {
    let (w, h) = (34.0, 20.0);
    let screen = RectF::new(r.x + (r.w - w) / 2.0, r.y + (r.h - h) / 2.0, w, h);
    p.stroke_round_rect(screen, 3.0, c.with_alpha(0.7), 1.0);
    let inner = screen.inset(2.0, 2.0);
    p.fill_round_rect(
        RectF::new(
            inner.x + f.0 * inner.w,
            inner.y + f.1 * inner.h,
            f.2 * inner.w,
            f.3 * inner.h,
        ),
        2.0,
        c,
    );
}

fn layout_and_paint() {
    let ok = with_menu(|m| {
        m.layout();
        m.render()
    });
    if ok == Some(false) {
        crate::render::reset_gfx();
        with_menu(|m| m.surface = None);
    }
}

/// The menu changed under a pointer that didn't move: what it is on now.
fn rehover() {
    let moved = with_menu(|m| {
        let at = m.pointer();
        let hover = at.and_then(|(x, y)| m.hit(x, y));
        let pin = at.and_then(|(x, y)| m.pin_at(x, y));
        let pin_moved = std::mem::replace(&mut m.pin_hover, pin) != pin;
        let moved = std::mem::replace(&mut m.hover, hover) != hover;
        (moved || pin_moved, pin_moved.then_some(pin))
    });
    let Some((moved, pin)) = moved else { return };
    if moved {
        paint();
    }
    if let Some(pin) = pin {
        pin_preview(pin);
    }
}

/// Closes a window from its row, without leaving the menu. The next row takes
/// its place.
fn close_window(hwnd: isize) {
    winlist::close(util::isize_to_hwnd(hwnd));
    with_menu(|m| {
        m.keep_top = true;
        m.remove_window(hwnd);
    });
    layout_and_paint();
    rehover();
}

/// Repaints the menu if it is open (badges or windows changed).
pub fn repaint_if_visible() {
    if with_menu(|m| m.visible) == Some(true) {
        paint();
    }
}

fn paint() {
    let ok = with_menu(|m| m.render());
    if ok == Some(false) {
        crate::render::reset_gfx();
        with_menu(|m| m.surface = None);
    }
}

/// Runs the selected row. The menu hides first so the target can take focus.
fn execute(index: usize) {
    let Some((row, main)) = with_menu(|m| (m.rows.get(index).cloned(), m.main)) else {
        return;
    };
    let Some(row) = row else { return };
    match row.kind {
        Kind::Note | Kind::Slider(..) => {}
        Kind::Battery(b) => {
            hide();
            b.open_settings();
        }
        Kind::NowPlaying(np) => {
            use crate::media::Cmd;
            match with_menu(|m| m.col).unwrap_or(0) {
                1 => crate::media::command_to(np.id, Cmd::Previous),
                2 => crate::media::command_to(np.id, Cmd::PlayPause),
                3 => crate::media::command_to(np.id, Cmd::Next),
                _ => {
                    hide();
                    crate::media::open_app(&np);
                }
            }
        }
        Kind::Tiles(tiles) | Kind::Sound(tiles) => {
            let col = with_menu(|m| m.col).unwrap_or(0);
            if let Some(t) = tiles.get(col) {
                run_tile(t.id);
            }
        }
        Kind::Window(h) => {
            hide();
            winlist::activate(util::isize_to_hwnd(h));
        }
        Kind::Clip(_) | Kind::Snippet(_) => {
            if let Some(clip) = clip_of(&row.kind) {
                let (hwnd, target) = with_menu(|m| (m.hwnd, m.previous)).unwrap_or_default();
                hide();
                crate::clipboard::paste(hwnd, &clip, target);
            }
        }
        Kind::Found(f) => {
            hide();
            f.open();
        }
        Kind::App(a) => {
            hide();
            apps::launch(&a);
        }
        Kind::Command(c) => {
            if let Some(it) = command_item(c) {
                if !press_footer(it) {
                    return;
                }
            }
            hide();
            crate::learn::opened(&row.title);
            run_command(c, main);
        }
    }
}

/// The footer item a command runs as.
fn command_footer(c: Command) -> crate::footer::Item {
    use crate::footer::Item;
    match c {
        Command::Settings => Item::WindowsSettings,
        Command::Mixer => Item::Mixer,
        Command::TaskManager => Item::TaskManager,
        Command::Explorer => Item::Explorer,
        Command::ShowDesktop => Item::ShowDesktop,
        Command::Lock => Item::Lock,
        Command::EditConfig => Item::Settings,
        Command::Quit => Item::Quit,
        Command::Notes => Item::Notes,
    }
}

/// The footer action matching a risky command, so both share one count.
fn command_item(c: Command) -> Option<crate::footer::Item> {
    Some(command_footer(c)).filter(|it| it.risky())
}

/// Counts a press on a risky action. True when it should run now.
fn press_footer(it: crate::footer::Item) -> bool {
    let press = with_menu(|m| m.confirm.press(crate::footer::key(it), it.risky()));
    match press {
        Some(crate::footer::Press::Run) => true,
        Some(crate::footer::Press::Armed) => {
            if let Some(h) = with_menu(|m| m.hwnd) {
                // Repaint when the confirmation lapses.
                unsafe {
                    let _ = SetTimer(Some(h), TIMER_LAPSE, 3100, None);
                }
            }
            paint();
            false
        }
        _ => false,
    }
}

/// Runs a tile. Toggles and media keys keep the menu open; everything else closes it.
fn run_tile(id: TileId) {
    let refresh = || {
        with_menu(|m| {
            m.rebuild_keep_selection();
        });
        paint();
    };
    match id {
        TileId::Mute => {
            crate::audio::toggle_master_mute();
            refresh();
        }
        TileId::Mixer => {
            let main = with_menu(|m| m.main);
            hide();
            if let Some(main) = main {
                crate::footer::Item::Mixer.run(main);
            }
        }
        TileId::Previous => crate::media::command(crate::media::Cmd::Previous),
        TileId::PlayPause => crate::media::command(crate::media::Cmd::PlayPause),
        TileId::Next => crate::media::command(crate::media::Cmd::Next),
        TileId::DarkMode => {
            system::toggle_dark_mode();
            let hwnd = with_menu(|m| {
                m.theme = Theme::current(m.theme_mode, true);
                (m.hwnd, m.theme.dark)
            });
            if let Some((h, dark)) = hwnd {
                apply_window_theme(h, dark);
            }
            refresh();
        }
        TileId::WiFi | TileId::Bluetooth => {
            let rid = if id == TileId::WiFi {
                crate::toggles::RadioId::WiFi
            } else {
                crate::toggles::RadioId::Bluetooth
            };
            if crate::toggles::radio(rid).is_some() {
                crate::toggles::toggle_radio(rid, post_radios_changed);
                refresh();
            } else {
                // No radio of that kind, or not readable: open its Settings page.
                hide();
                apps::open(if id == TileId::WiFi {
                    "ms-settings:network-wifi"
                } else {
                    "ms-settings:bluetooth"
                });
            }
        }
        TileId::NightLight => {
            if crate::toggles::toggle_night_light() {
                refresh();
            } else {
                hide();
                apps::open("ms-settings:nightlight");
            }
        }
        TileId::Dnd => {
            if crate::toggles::toggle_dnd() {
                refresh();
            } else {
                hide();
                apps::open("ms-settings:notifications");
            }
        }
        TileId::Profile(i) => {
            if let Some(p) = crate::profiles::list().get(i) {
                crate::profiles::apply(&p.name);
            }
            refresh();
        }
        TileId::Hdr(i) => {
            let d = crate::toggles::hdr_displays().into_iter().nth(i);
            if d.as_ref()
                .is_some_and(|d| crate::toggles::set_hdr(d, !d.on))
            {
                refresh();
            } else {
                hide();
                apps::open("ms-settings:display-hdr");
            }
        }
        TileId::Zone(i) => {
            let target = with_menu(|m| m.layout_target().map(|h| (h, m.gap))).flatten();
            hide();
            if let Some((h, gap)) = target {
                if let Some((_, rects)) = crate::overlay::zones_for_window(h, gap) {
                    if let Some(r) = rects.get(i) {
                        crate::zoned::place(h, *r);
                        winlist::activate(h);
                    }
                }
            }
        }
        TileId::Desktop(i) => {
            hide();
            crate::vdesk::switch_to(i);
        }
        TileId::NewDesktop => {
            hide();
            crate::vdesk::create();
        }
        TileId::EditZones => {
            let at = with_menu(|m| (m.anchor, m.main));
            hide();
            if let Some((at, main)) = at {
                // The app opens the editor with the current theme and gap settings.
                crate::app::post_action(main, crate::app::Action::ZoneEditor, at);
            }
        }
        TileId::Snap(snap) => {
            let target = with_menu(|m| m.layout_target()).flatten();
            hide();
            if let Some(h) = target {
                layout::snap(h, snap);
                winlist::activate(h);
            }
        }
    }
}

fn run_command(c: Command, main: HWND) {
    command_footer(c).run(main);
}

fn dip_point(lparam: LPARAM) -> Option<(f32, f32)> {
    with_menu(|m| crate::util::lparam_dip(lparam, m.scale()))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        crate::find::WM_BECKON_FOUND => {
            let got = with_menu(|m| {
                let ours = m.visible && wparam.0 as u64 == m.found_gen;
                if !ours || !crate::find::take_results(m.found_gen, &mut m.found_extra) {
                    return false;
                }
                m.rebuild_keep_selection();
                true
            });
            if got == Some(true) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Clicking anywhere else closes the menu. Focus can bounce while the
            // menu is being brought to the front; that is not a click-away.
            let settling = with_menu(|m| {
                windows::Win32::System::SystemInformation::GetTickCount64()
                    .saturating_sub(m.opened_at)
                    < 400
            })
            .unwrap_or(false);
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && is_visible() && crate::popup::is_open()
            {
                // A Beckon menu of ours took focus; it hands it back.
            } else if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && is_visible() && settling {
                let _ = PostMessageW(Some(hwnd), WM_MENU_REACTIVATE, WPARAM(0), LPARAM(0));
            } else if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && is_visible() {
                hide();
            }
            LRESULT(0)
        }
        WM_MENU_CLICKAWAY => {
            // The window previews the menu's pins open belong to the menu.
            let on_preview = crate::preview::contains(crate::app::unpack_point(lparam));
            if is_visible() && !crate::popup::is_open() && !on_preview {
                CLICKED_AWAY_AT.with(|c| c.set(crate::util::now_ms()));
                hide();
            }
            LRESULT(0)
        }
        WM_MENU_RADIOS => {
            let shown = with_menu(|m| {
                if m.visible && m.section == MenuSection::QuickSettings {
                    m.rebuild_keep_selection();
                    true
                } else {
                    false
                }
            });
            if shown == Some(true) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_MENU_NAMES => {
            let shown = with_menu(|m| {
                if m.visible {
                    m.rebuild_keep_selection();
                }
                m.visible
            });
            if shown == Some(true) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_MENU_REACTIVATE => {
            if is_visible() {
                winlist::activate(hwnd);
                let _ = SetFocus(Some(hwnd));
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            // Editing keys for the search box first. While it is empty, Left,
            // Right, Home, End and Delete keep their menu meanings (tiles,
            // sliders, closing the selected window).
            let edited = with_menu(|m| {
                let typed = !m.query.is_empty();
                if !typed && vk == VK_DELETE {
                    return None;
                }
                let changed = crate::textbox::key(&mut m.query, vk, typed)?;
                m.caret_on = true;
                if changed {
                    m.coast.stop();
                    m.scroll = 0.0;
                    m.rebuild_rows();
                }
                Some(changed)
            })
            .flatten();
            if let Some(changed) = edited {
                if changed {
                    layout_and_paint();
                } else {
                    paint();
                }
                return LRESULT(0);
            }
            match vk {
                VK_ESCAPE => hide(),
                VK_DOWN | VK_TAB if vk == VK_DOWN || GetKeyState(VK_SHIFT.0 as i32) >= 0 => {
                    with_menu(|m| m.move_selection(1));
                    paint();
                }
                VK_UP | VK_TAB => {
                    with_menu(|m| m.move_selection(-1));
                    paint();
                }
                VK_LEFT | VK_RIGHT => {
                    let right = vk == VK_RIGHT;
                    let big = GetKeyState(VK_CONTROL.0 as i32) < 0;
                    let handled = with_menu(|m| {
                        let i = m.selected;
                        let step = if big { 10 } else { 2 };
                        if m.nudge_slider(i, if right { step } else { -step }) {
                            return true;
                        }
                        let n = m.tile_count(i);
                        if m.has_buttons(i) {
                            m.col = if right {
                                (m.col + 1) % n
                            } else {
                                (m.col + n - 1) % n
                            };
                            return true;
                        }
                        false
                    });
                    if handled != Some(true) {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    }
                    paint();
                }
                VK_RETURN | VK_SPACE
                    if vk == VK_RETURN
                        || with_menu(|m| m.has_buttons(m.selected)) == Some(true) =>
                {
                    if let Some(i) = with_menu(|m| m.selected) {
                        execute(i);
                    }
                }
                VK_DELETE => {
                    // Close the selected window without leaving the menu.
                    let target = with_menu(|m| match m.rows.get(m.selected).map(|r| &r.kind) {
                        Some(Kind::Window(h)) => Some(*h),
                        _ => None,
                    })
                    .flatten();
                    if let Some(h) = target {
                        close_window(h);
                    }
                }
                VK_PRIOR | VK_NEXT => {
                    with_menu(|m| m.move_page(vk == VK_NEXT));
                    paint();
                }
                // While something is typed they move the caret.
                VK_HOME | VK_END => {
                    with_menu(|m| {
                        m.selected = if vk == VK_HOME {
                            m.first_selectable_from(0, 1)
                        } else {
                            m.first_selectable_from(m.rows.len().saturating_sub(1), -1)
                        };
                        m.col = 0;
                    });
                    paint();
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        // Alt+F4: only hide, this window is used again.
        WM_CLOSE => {
            hide();
            LRESULT(0)
        }
        WM_CHAR => {
            let ch = wparam.0 as u32;
            let changed = with_menu(|m| {
                // Space on a tile row pressed the tile (see WM_KEYDOWN).
                if ch == 0x20 && m.query.is_empty() && m.has_buttons(m.selected) {
                    return false;
                }
                if !crate::textbox::char_in(&mut m.query, ch) {
                    return false;
                }
                m.caret_on = true;
                m.coast.stop();
                m.scroll = 0.0;
                m.rebuild_rows();
                true
            });
            if changed == Some(true) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_LAPSE => {
            let _ = KillTimer(Some(hwnd), TIMER_LAPSE);
            paint();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CARET => {
            with_menu(|m| m.caret_on = !m.caret_on);
            paint();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip_point(lparam) {
                let in_box = with_menu(|m| {
                    if !crate::textbox::contains(&m.query, x, y) {
                        return false;
                    }
                    crate::textbox::mouse_down(&mut m.query, x);
                    m.selecting = true;
                    m.caret_on = true;
                    true
                });
                if in_box == Some(true) {
                    SetCapture(hwnd);
                    paint();
                    return LRESULT(0);
                }
                with_menu(|m| m.down = m.target(x, y));
                // The icon of a sound slider mutes it.
                let muted = with_menu(|m| {
                    let i = m.hit_row(x, y)?;
                    let r = *m.row_rects.get(i)?;
                    if x >= r.x + 38.0 {
                        return None;
                    }
                    match m.rows[i].kind {
                        Kind::Slider(SliderId::App(a), _) => toggle_app_slider(a),
                        Kind::Slider(SliderId::Volume, _) => crate::audio::toggle_master_mute(),
                        _ => return None,
                    }
                    m.selected = i;
                    Some(())
                })
                .flatten();
                if muted.is_some() {
                    paint();
                    return LRESULT(0);
                }
                let drag = with_menu(|m| {
                    let i = m.hit_row(x, y)?;
                    if !matches!(m.rows[i].kind, Kind::Slider(..)) {
                        return None;
                    }
                    m.selected = i;
                    // Its name and its number are not part of the slider.
                    let grabbed = on_track(*m.row_rects.get(i)?, x);
                    if grabbed {
                        let v = m.slider_value_at(i, x)?;
                        m.dragging = Some(i);
                        m.set_slider(i, v);
                    }
                    Some(grabbed)
                })
                .flatten();
                if let Some(grabbed) = drag {
                    if grabbed {
                        SetCapture(hwnd);
                    }
                    paint();
                }
            }
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = with_menu(|m| {
                let by = m.coast.step(hwnd)?;
                (m.scroll_rows(by) && m.visible).then_some(())
            });
            if moved.flatten().is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // The wheel adjusts the slider under the pointer, else scrolls.
            let mut pt = crate::util::lparam_point(lparam);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let delta = crate::util::wheel_delta(wparam);
            let changed = with_menu(|m| {
                let s = m.scale();
                let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
                let h = m.size_px.1 as f32 / s;
                let strip_top = h - footer_h(m.footer.len()) - m.pins_h();
                if m.pins_shown() && y >= strip_top && y < h - footer_h(m.footer.len()) {
                    let moved = m.scroll_pins(-crate::util::wheel_steps(wparam, 1.0));
                    return moved.then_some(true);
                }
                // A slider that scrolls in under the pointer is left alone.
                let scrolling = m.wheel_scrolled.is_some_and(|t| t.elapsed() < WHEEL_PAUSE);
                if let Some(i) = m.hit_row(x, y).filter(|_| !scrolling) {
                    if matches!(m.rows[i].kind, Kind::Slider(..)) {
                        let by = crate::util::wheel_steps(wparam, 2.0);
                        return (by != 0 && m.nudge_slider(i, by)).then_some(false);
                    }
                }
                if m.rows_view().1 > 0.0 {
                    m.wheel_scrolled = Some(std::time::Instant::now());
                }
                let by = -delta as f32 / 120.0 * 3.0 * ROW_H;
                let by = m.coast.turn(hwnd, delta, by);
                m.scroll_rows(by).then_some(false)
            })
            .flatten();
            if let Some(pins) = changed {
                paint();
                if pins {
                    rehover();
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let scale = with_menu(|m| m.scale()).unwrap_or(1.0);
            let on_text =
                |x, y| with_menu(|m| crate::textbox::contains(&m.query, x, y)).unwrap_or(false);
            if util::text_cursor(hwnd, lparam, scale, on_text) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            with_menu(|m| {
                m.dragging = None;
                m.selecting = false;
            });
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(lparam) {
                let selected = with_menu(|m| {
                    m.selecting
                        .then(|| crate::textbox::mouse_drag(&mut m.query, x))
                })
                .flatten();
                if selected.is_some() {
                    paint();
                    return LRESULT(0);
                }
                let dragged = with_menu(|m| {
                    let i = m.dragging?;
                    let v = m.slider_value_at(i, x)?;
                    m.set_slider(i, v);
                    Some(())
                })
                .flatten();
                if dragged.is_some() {
                    paint();
                    return LRESULT(0);
                }
                let changed = with_menu(|m| {
                    if !m.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        m.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let f = m.footer_at(x, y);
                    let mut fc = std::mem::replace(&mut m.footer_hover, f) != f;
                    let ph = m.pin_at(x, y);
                    let pin_moved = std::mem::replace(&mut m.pin_hover, ph) != ph;
                    if pin_moved {
                        PIN_PREVIEW.with(|c| c.set(Some(ph)));
                    }
                    fc |= pin_moved;
                    let ch = m.on_cmd(x, y);
                    fc |= std::mem::replace(&mut m.cmd_hover, ch) != ch;
                    let h = m.hit(x, y);
                    (std::mem::replace(&mut m.hover, h) != h) | fc
                });
                if changed == Some(true) {
                    paint();
                }
                if let Some(ph) = PIN_PREVIEW.with(|c| c.take()) {
                    pin_preview(ph);
                }
                crate::preview::pointer_moved();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::preview::leave();
            with_menu(|m| {
                m.tracking = false;
                m.hover = None;
                m.footer_hover = None;
                m.pin_hover = None;
                m.cmd_hover = false;
            });
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if with_menu(|m| std::mem::take(&mut m.selecting)) == Some(true) {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            if with_menu(|m| m.dragging.is_some()) == Some(true) {
                let _ = ReleaseCapture();
                with_menu(|m| m.dragging = None);
                return LRESULT(0);
            }
            if let Some((x, y)) = dip_point(lparam) {
                let clicked = with_menu(|m| {
                    let down = m.down.take();
                    down.is_some() && down == m.target(x, y)
                });
                if clicked != Some(true) {
                    return LRESULT(0);
                }
                if with_menu(|m| m.on_cmd(x, y)) == Some(true) {
                    commands_menu(hwnd);
                    return LRESULT(0);
                }
                if let Some(i) = with_menu(|m| m.pin_at(x, y)).flatten() {
                    open_bar_pin(hwnd, i);
                    return LRESULT(0);
                }
                if let Some(it) = with_menu(|m| m.footer_at(x, y)).flatten() {
                    if press_footer(it) {
                        let main = with_menu(|m| m.main);
                        hide();
                        if let Some(main) = main {
                            it.run(main);
                        }
                    }
                    return LRESULT(0);
                }
                let on_x = with_menu(|m| {
                    let (i, c) = m.hit(x, y)?;
                    match m.rows[i].kind {
                        Kind::Window(h) if c == 1 => Some(h),
                        _ => None,
                    }
                });
                if let Some(h) = on_x.flatten() {
                    close_window(h);
                    return LRESULT(0);
                }
                let hit = with_menu(|m| {
                    let (i, c) = m.hit(x, y)?;
                    m.selected = i;
                    m.col = c;
                    Some(i)
                })
                .flatten();
                if let Some(i) = hit {
                    execute(i);
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some((x, y)) = dip_point(lparam) {
                if let Some(i) = with_menu(|m| m.pin_at(x, y)).flatten() {
                    pin_menu(hwnd, i);
                    return LRESULT(0);
                }
                let row = with_menu(|m| {
                    let i = m.hit_row(x, y)?;
                    Some((i, m.rows[i].kind.clone(), m.theme))
                });
                match row.flatten() {
                    Some((i, Kind::Clip(_) | Kind::Snippet(_), _)) => clip_menu(hwnd, i),
                    Some((_, Kind::Window(h), theme)) => {
                        crate::bar::window_menu(util::isize_to_hwnd(h), theme)
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            // Middle click on a window row closes that window.
            if let Some((x, y)) = dip_point(lparam) {
                // On a pin: a new window of that app.
                if let Some(i) = with_menu(|m| m.pin_at(x, y)).flatten() {
                    let pin = with_menu(|m| m.bar_pins.get(i).cloned()).flatten();
                    if let Some(pin) = pin.filter(|p| !p.is_folder()) {
                        crate::preview::hide();
                        hide();
                        crate::pins::launch(&pin);
                    }
                    return LRESULT(0);
                }
                let target = with_menu(|m| {
                    m.hit_row(x, y).and_then(|i| match m.rows[i].kind {
                        Kind::Window(h) => Some(h),
                        _ => None,
                    })
                })
                .flatten();
                if let Some(h) = target {
                    close_window(h);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

thread_local! {
    /// A pin hover change waiting for its preview (set inside the menu borrow).
    static PIN_PREVIEW: std::cell::Cell<Option<Option<usize>>> = const { std::cell::Cell::new(None) };
}

/// Hovering a running pin shows its windows' previews above it, as on the bar.
fn pin_preview(pin: Option<usize>) {
    let Some(i) = pin else {
        crate::preview::leave();
        return;
    };
    let running = with_menu(|m| m.pin_running().get(i).cloned().unwrap_or_default());
    let (Some(running), Some(anchor), Some(theme)) =
        (running, pin_anchor(i), with_menu(|m| m.theme))
    else {
        return;
    };
    if running.is_empty() {
        crate::preview::leave();
        return;
    }
    let wins = running.into_iter().map(util::isize_to_hwnd).collect();
    crate::preview::hover(wins, anchor, true, theme);
}

thread_local! {
    /// The apps behind the quick settings app sliders, refreshed with the rows.
    static QUICK_APPS: RefCell<Vec<crate::audio::App>> = const { RefCell::new(Vec::new()) };
}

/// One slider per app heard in the last 30 seconds (playing first, at most
/// 5); the Mixer button has the rest. An app that falls silent while the menu
/// is open keeps its slider.
fn app_sliders() -> Vec<Row> {
    const MAX: usize = 5;
    let shown: Vec<String> =
        QUICK_APPS.with(|q| q.borrow().iter().map(|a| a.key.clone()).collect());
    let apps = crate::audio::quick_apps(MAX, &shown);
    let rows = apps
        .iter()
        .map(|a| Row {
            kind: Kind::Slider(
                SliderId::App(app_id(&a.key)),
                (a.volume() * 100.0).round() as u32,
            ),
            title: a.name.clone(),
            subtitle: String::new(),
            header: None,
            score: 0,
        })
        .collect();
    QUICK_APPS.with(|q| *q.borrow_mut() = apps);
    rows
}

fn app_id(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

/// Does something with the app behind a quick settings slider, if it is there.
fn quick_app<R>(id: u64, f: impl FnOnce(&crate::audio::App) -> R) -> Option<R> {
    QUICK_APPS.with(|q| q.borrow().iter().find(|a| app_id(&a.key) == id).map(f))
}

/// Mutes or unmutes the app behind a quick settings slider.
fn toggle_app_slider(id: u64) {
    quick_app(id, |a| a.set_muted(!a.muted()));
}

/// After a popup of ours closes: close the menu too if the popup was dismissed
/// by clicking another app, else give the menu its focus back. True if the
/// menu is still open.
fn after_popup(hwnd: HWND) -> bool {
    if crate::popup::lost_focus() {
        hide();
        return false;
    }
    unsafe {
        crate::winlist::activate(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    paint();
    true
}

/// Shows a pop-up menu at the pointer; the cursor menu gets its focus back
/// after it, if it is up.
pub fn ask(items: Vec<crate::popup::Item>, theme: Theme) -> Option<usize> {
    let picked = crate::popup::show(items, theme);
    if let Some(hwnd) = with_menu(|m| m.visible.then_some(m.hwnd)).flatten() {
        after_popup(hwnd);
    }
    picked
}

/// The ☰ button: the configured pop-up items.
fn commands_menu(hwnd: HWND) {
    let (Some(theme), Some(items), Some(anchor)) = (
        with_menu(|m| m.theme),
        with_menu(|m| m.popup.clone()),
        with_menu(|m| {
            let r = m.cmd_rect?;
            let s = m.scale();
            let mut wr = RECT::default();
            unsafe {
                let _ = GetWindowRect(m.hwnd, &mut wr);
            }
            Some(POINT {
                x: wr.left + ((r.x + r.w / 2.0) * s) as i32,
                y: wr.top + (r.y * s) as i32,
            })
        })
        .flatten(),
    ) else {
        return;
    };
    let picked = crate::footer::popup(&items, theme, anchor);
    if !after_popup(hwnd) {
        return;
    }
    let Some(it) = picked else {
        return;
    };
    // Risky items (lock, restart, quit...) still need their confirming presses:
    // they count on the matching footer icon, which shows how many are left.
    if !press_footer(it) {
        return;
    }
    let main = with_menu(|m| m.main);
    hide();
    if let Some(main) = main {
        it.run(main);
    }
}

/// Screen point at the top centre of a pin cell, for lists opened from it.
fn pin_anchor(i: usize) -> Option<POINT> {
    with_menu(|m| {
        let (r, _) = m.pin_rects.iter().find(|(_, x)| *x == i)?;
        let s = m.scale();
        let mut wr = RECT::default();
        unsafe {
            let _ = GetWindowRect(m.hwnd, &mut wr);
        }
        Some(POINT {
            x: wr.left + ((r.x + r.w / 2.0) * s) as i32,
            y: wr.top + (r.y * s) as i32,
        })
    })
    .flatten()
}

/// Opens a mirrored bar pin: launches it, or opens a folder or group's list.
fn open_bar_pin(_hwnd: HWND, i: usize) {
    let Some((pin, running)) = with_menu(|m| {
        m.bar_pins
            .get(i)
            .cloned()
            .map(|p| (p, m.pin_running().get(i).cloned().unwrap_or_default()))
    })
    .flatten() else {
        return;
    };
    let anchor = pin_anchor(i);
    let theme = with_menu(|m| m.theme);
    crate::preview::hide();
    hide();
    if !running.is_empty() {
        // The app is open: switch to it (stepping through its windows) rather
        // than starting another copy. Middle-click starts a new one.
        match running.as_slice() {
            [one] => winlist::activate(util::isize_to_hwnd(*one)),
            many => crate::appgroup::click(many),
        }
    } else if pin.is_folder() {
        if let (Some(a), Some(t)) = (anchor, theme) {
            crate::folders::toggle(i, &pin, a, true, t);
        }
    } else {
        crate::pins::launch(&pin);
    }
}

/// Right-click on a mirrored bar pin.
/// The clip behind a clipboard or snippet row.
fn clip_of(kind: &Kind) -> Option<crate::clipboard::Clip> {
    match kind {
        Kind::Clip(i) => crate::clipboard::history().get(*i).cloned(),
        Kind::Snippet(i) => crate::clipboard::snippets()
            .get(*i)
            .map(|s| crate::clipboard::Clip::Text(s.text.clone())),
        _ => None,
    }
}

/// Right-click menu of a clipboard row: paste, pin/unpin, delete, clear.
fn clip_menu(hwnd: HWND, index: usize) {
    use crate::popup::{icons, Item};
    const PASTE: usize = 1;
    const PIN: usize = 2;
    const UNPIN: usize = 3;
    const DELETE: usize = 4;
    const CLEAR: usize = 5;
    const COPY: usize = 6;
    let Some((kind, theme)) =
        with_menu(|m| m.rows.get(index).map(|r| (r.kind.clone(), m.theme))).flatten()
    else {
        return;
    };
    let Some(clip) = clip_of(&kind) else { return };
    let mut items = vec![
        Item::new(PASTE, "Paste").icon('\u{E77F}'),
        Item::new(COPY, "Copy").icon('\u{E8C8}'),
        Item::sep(),
    ];
    match kind {
        Kind::Snippet(_) => items.push(Item::new(UNPIN, "Unpin snippet").icon(icons::UNPIN)),
        _ if clip.text().is_some() => items.push(Item::new(PIN, "Pin as snippet").icon(icons::PIN)),
        _ => {}
    }
    if matches!(kind, Kind::Clip(_)) {
        items.push(Item::new(DELETE, "Delete").icon('\u{E74D}'));
        items.push(Item::new(CLEAR, "Clear history").icon(icons::CLOSE_ALL));
    }
    let picked = crate::popup::show(items, theme);
    if !after_popup(hwnd) {
        return;
    }
    match (picked, kind) {
        (Some(PASTE), _) => {
            let (hwnd, target) = with_menu(|m| (m.hwnd, m.previous)).unwrap_or_default();
            hide();
            crate::clipboard::paste(hwnd, &clip, target);
            return;
        }
        (Some(COPY), _) => {
            crate::clipboard::set(hwnd, &clip);
        }
        (Some(PIN), _) => {
            if let Some(t) = clip.text() {
                crate::clipboard::pin_snippet(t);
            }
        }
        (Some(UNPIN), Kind::Snippet(i)) => crate::clipboard::unpin_snippet(i),
        // By content: the history may have moved while the popup was open.
        (Some(DELETE), Kind::Clip(_)) => crate::clipboard::remove_clip(&clip),
        (Some(CLEAR), _) => crate::clipboard::clear(),
        _ => return,
    }
    with_menu(|m| m.rebuild_rows());
    layout_and_paint();
}

fn pin_menu(hwnd: HWND, i: usize) {
    use crate::popup::{icons, Image, Item};
    const OPEN: usize = 1;
    const UNPIN: usize = 2;
    const LEFT: usize = 3;
    const RIGHT: usize = 4;
    const NEW: usize = 5;
    const CLOSE_ALL: usize = 6;
    /// Window entries are numbered from here.
    const WIN: usize = 100;
    let Some((pin, count, theme)) = with_menu(|m| {
        m.bar_pins
            .get(i)
            .cloned()
            .map(|p| (p, m.bar_pins.len(), m.theme))
    })
    .flatten() else {
        return;
    };
    let mut items = Vec::new();
    let open = Item::header(OPEN, &pin.name);
    items.push(if pin.group {
        open.icon(icons::FOLDER)
    } else if crate::pins::is_url(&pin.target) {
        open.icon(icons::OPEN)
    } else {
        open.image(Image::Target(pin.target.clone()))
    });
    items.push(Item::sep());
    let running =
        with_menu(|m| m.pin_running().get(i).cloned().unwrap_or_default()).unwrap_or_default();
    if !running.is_empty() && !pin.is_folder() {
        let all = winlist::windows();
        for (n, h) in running.iter().enumerate() {
            let title: String = all
                .iter()
                .find(|w| w.hwnd.0 as isize == *h)
                .map(|w| w.title.chars().take(60).collect())
                .unwrap_or_default();
            items.push(Item::new(WIN + n, &title).image(Image::Window(*h)));
        }
        items.push(Item::new(NEW, "New window").icon(icons::ADD));
        let label = if running.len() == 1 {
            "Close window".to_string()
        } else {
            format!("Close all {} windows", running.len())
        };
        items.push(Item::new(CLOSE_ALL, &label).icon(icons::CLOSE_ALL));
        items.push(Item::sep());
    }
    if i > 0 {
        items.push(Item::new(LEFT, "Move left").icon(icons::LEFT));
    }
    if i + 1 < count {
        items.push(Item::new(RIGHT, "Move right").icon(icons::RIGHT));
    }
    items.push(Item::new(UNPIN, "Unpin from the bar").icon(icons::UNPIN));
    let picked = crate::popup::show(items, theme);
    if !after_popup(hwnd) {
        return;
    }
    let edit = |f: &dyn Fn(&mut Vec<crate::pins::Pin>)| {
        let mut pins = crate::pins::Pins::load();
        f(&mut pins.bar);
        pins.save();
        crate::bar::reload_pins();
        with_menu(|m| m.bar_pins.clone_from(&pins.bar));
        layout_and_paint();
    };
    match picked {
        Some(OPEN) => open_bar_pin(hwnd, i),
        Some(NEW) => {
            hide();
            crate::pins::launch(&pin);
        }
        Some(CLOSE_ALL) => {
            for h in &running {
                winlist::close(util::isize_to_hwnd(*h));
            }
        }
        Some(n) if n >= WIN && n - WIN < running.len() => {
            hide();
            winlist::activate(util::isize_to_hwnd(running[n - WIN]));
        }
        Some(UNPIN) => edit(&|b| {
            if let Some(at) = b
                .iter()
                .position(|p| p.target == pin.target && p.name == pin.name)
            {
                b.remove(at);
            }
        }),
        Some(LEFT) => edit(&|b| {
            if i > 0 && i < b.len() {
                b.swap(i - 1, i);
            }
        }),
        Some(RIGHT) => edit(&|b| {
            if i + 1 < b.len() {
                b.swap(i, i + 1);
            }
        }),
        _ => {}
    }
}

/// Frees the hidden panel's drawing buffers (see `app::schedule_trim`); the
/// next paint grows them back.
pub fn trim() {
    with_menu(|m| {
        if unsafe { IsWindowVisible(m.hwnd).as_bool() } {
            return;
        }
        if let Some(s) = m.surface.as_mut() {
            let _ = s.resize(1, 1);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn a_menu_too_high_for_either_side_opens_beside_the_pointer() {
        let at = POINT { x: 900, y: 500 };
        let size = (440, 860);
        // Below it would have to cover the pointer.
        let (x, y) = place_at(at, size, false, false, &WORK, 12);
        assert!(x < at.x && y < at.y && y + size.1 > at.y);
        let (x, y) = place_at(at, size, false, true, &WORK, 12);
        assert_eq!((x, y), (912, 1040 - 12 - 860));
        // On the other side near the right edge.
        let at = POINT { x: 1700, y: 500 };
        let (x, _) = place_at(at, size, false, true, &WORK, 12);
        assert_eq!(x + size.0, 1700 - 12);
    }

    #[test]
    fn the_best_of_all_groups_come_first() {
        let row = |title: &str, header, score| Row {
            title: title.into(),
            header,
            score,
            ..Row::note("")
        };
        let shown = |rows: Vec<Row>| -> Vec<(String, Option<&str>)> {
            rows.into_iter().map(|r| (r.title, r.header)).collect()
        };
        let line = |t: &str, h| (t.to_string(), h);
        let rows = vec![
            row("4", Some(ANSWER), 10_000),
            row("w1", Some("Windows"), 900),
            row("w2", None, 500),
            row("a1", Some("Apps"), 1000),
            row("c1", Some("Commands"), 800),
            row("c2", None, 700),
            row("c3", None, 600),
        ];
        assert_eq!(
            shown(best_first(rows)),
            [
                line("4", Some(ANSWER)),
                line("a1", Some("Best matches")),
                line("w1", None),
                line("c1", None),
                line("c2", None),
                line("w2", Some("Windows")),
                line("c3", Some("Commands")),
            ]
        );
        // One group needs no best ones.
        let rows = vec![row("w1", Some("Windows"), 9), row("w2", None, 5)];
        assert_eq!(shown(best_first(rows))[0], line("w1", Some("Windows")));
    }

    #[test]
    fn what_is_found_never_moves_the_search_box() {
        let bottom = 1040 - 12;
        // Room for all of it, then for some of it.
        assert_eq!(grow_down(300, 400, bottom, 320), (300, 400));
        assert_eq!(grow_down(500, 900, bottom, 320), (500, 528));
        // A small menu near the bottom of the screen: too little room.
        assert_eq!(grow_down(900, 700, bottom, 320), (708, 320));
        assert_eq!(grow_down(900, 100, bottom, 320), (900, 100));
    }

    #[test]
    fn only_the_track_of_a_slider_takes_a_press() {
        let r = RectF::new(10.0, 0.0, 420.0, SLIDER_H);
        let t = slider_track(r);
        assert!(on_track(r, t.x) && on_track(r, t.x + t.w));
        assert!(on_track(r, t.x - 8.0), "the knob at 0");
        assert!(!on_track(r, r.x + 60.0), "the name");
        assert!(!on_track(r, r.x + r.w - 20.0), "the number");
    }

    #[test]
    fn sound_buttons_fill_the_row_and_media_keys_stay_small() {
        let r = RectF::new(10.0, 0.0, 440.0, SOUND_H);
        let ids = [
            TileId::Mute,
            TileId::Previous,
            TileId::PlayPause,
            TileId::Next,
            TileId::Mixer,
        ];
        let all: Vec<Tile> = ids.iter().map(|id| tile(*id, "", false)).collect();
        let without_keys = vec![all[0].clone(), all[4].clone()];
        for tiles in [all, without_keys] {
            let rects = sound_rects(r, &tiles);
            let last = rects.last().unwrap();
            assert!((last.x + last.w - (r.x + r.w - 4.0)).abs() < 0.01);
            assert_eq!(rects[0].w, last.w);
            assert!(rects.windows(2).all(|w| w[1].x >= w[0].x + w[0].w));
            for (t, tr) in tiles.iter().zip(&rects) {
                assert_eq!(t.id.is_media_key(), tr.w == SOUND_ICON_W);
            }
        }
    }
}
