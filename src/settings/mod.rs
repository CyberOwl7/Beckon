//! Beckon Settings: a window with one page per area. Every change is written to
//! config.toml right away (keeping comments and hand edits, via toml_edit), and
//! Beckon's file watcher applies it live.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::render::{Painter, RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::{monitors, util, zones};

mod act;
mod dialogs;
mod draw;
mod focus;
mod keys;
mod pages;
mod rows;
mod store;

use act::*;
use dialogs::*;
use draw::*;
use focus::*;
use keys::*;
use pages::*;
use rows::*;
use store::*;

pub use dialogs::{pick, save_as};
pub use draw::{draw_screen, draw_switch};
pub use pages::BAR_STYLES;
pub use rows::name_of;
pub use store::{save_tray_lists, set_quiet_app, set_updates, set_value};

pub const CLASS: &str = "Beckon.Settings";
const HOTKEY_PROBE_ID: i32 = 0xBEC;

const NAV_W: f32 = 240.0;
const PAD: f32 = 28.0;
const ROW_H: f32 = 64.0;
const ROW_SHORT_H: f32 = 48.0;
/// How far rows that belong to the one above them are set in.
const INDENT: f32 = 24.0;
const HEADER_H: f32 = 40.0;
const CTL_H: f32 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Look,
    Bar,
    Start,
    Menu,
    Sound,
    Notifications,
    Zones,
    Keyboard,
    Games,
    SignIn,
    Profiles,
    About,
}

const PAGES: [(Page, &str, char); 12] = [
    (Page::Look, "Look", '\u{E771}'),
    (Page::Bar, "Bar", '\u{E75B}'),
    (Page::Start, "Start and search", '\u{E8FC}'),
    (Page::Menu, "Cursor menu", '\u{E8A9}'),
    (Page::Sound, "Sound", '\u{E767}'),
    (Page::Notifications, "Notifications and clock", '\u{E7E7}'),
    (Page::Zones, "Zones", '\u{E80A}'),
    (Page::Keyboard, "Keyboard", '\u{E765}'),
    (Page::Games, "Games", '\u{E7FC}'),
    (Page::SignIn, "Sign-in and shell", '\u{E7E8}'),
    (Page::Profiles, "Profiles", '\u{E77B}'),
    (Page::About, "About and help", '\u{E946}'),
];

/// What a row shows on its right side.
#[derive(Debug, Clone)]
enum Ctl {
    Header,
    Note,
    Toggle(bool),
    /// Options as (value, label) and the current value. A list that opens
    /// where they don't fit beside each other.
    Choice(Vec<(String, String)>, String),
    /// The same with pictures, over the whole row: (value, label, text).
    Cards(Vec<(String, String, String)>, String),
    Number {
        value: i64,
        unit: &'static str,
    },
    Hotkey(String),
    Buttons(Vec<String>),
    /// A zone layout preview with previous/next/edit buttons.
    Zones(Vec<crate::layout::Frac>),
    /// A text field being edited (renaming a pin).
    Edit,
}

/// What a row changes.
#[derive(Debug, Clone, PartialEq)]
enum Act {
    None,
    /// A config value at this path.
    Set(Vec<String>),
    Number(Vec<String>, std::ops::RangeInclusive<i64>, i64),
    Hotkey(String),
    StartPin(usize),
    StartPinAdd,
    BarPin(usize),
    BarAdd,
    GroupItem(usize, usize),
    GroupAdd(usize),
    /// An entry of a string list in config: path, entry, whether it is shown.
    ListItem(Vec<String>, String, bool),
    TrayPin(String),
    /// A footer item (by config name) and where it is listed: the bottom row,
    /// the ☰ pop-up, or neither.
    Footer(String, FooterPlace),
    ZoneMonitor(usize),
    NotifyAccess,
    About(AboutAct),
    /// A search result heading: open this page (index into PAGES).
    GoTo(usize),
    /// Remove app sound rule i.
    RuleRemove(usize),
    /// Take this program off the "quiet while gaming" list.
    QuietRemove(String),
    /// Add a program to that list: from running apps, or by browsing.
    QuietAdd,
    /// Add a program to the startup apps, the same way.
    StartupAdd,
    /// Whether this program starts at sign-in.
    StartupApp(String),
    /// A profile's buttons (Switch, Update, Rename, Delete), by name.
    Profile(String),
    ProfileSave,
    /// Empty the list of what was opened (see `learn`).
    ForgetOpened,
    /// The weather city: Change / Clear.
    WeatherCity,
    /// The custom accent colour: Change / Reset.
    CustomColor,
    /// Which monitor the style rows on the Bar page edit.
    PickMonitor,
    /// Take a monitor's own style away.
    MonitorReset(usize),
    /// A monitor's own wallpaper (by Windows' name of it): Choose / Reset.
    Picture(String),
    /// A monitor's own bar style.
    MonitorMode(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AboutAct {
    Folders,
    Pause,
    Install,
    Uninstall,
    Update,
    Backup,
    Report,
    Problem,
    Welcome,
    Shell,
    ShellAtSignIn,
}

#[derive(Debug, Clone)]
struct Row {
    title: String,
    desc: String,
    ctl: Ctl,
    act: Act,
    /// Has rows of its own that fold away, by this name.
    fold: Option<&'static str>,
    /// Is one of those rows.
    inside: Option<&'static str>,
}

/// Where a row is on the page, and how its parts share the room.
#[derive(Debug, Clone)]
struct Place {
    /// From the top of the page's content.
    y: f32,
    h: f32,
    title: crate::render::Lines,
    desc: crate::render::Lines,
    ctl_w: f32,
    /// A choice that is a list to open.
    list: bool,
}

/// A number being changed with the slider or the keyboard: what it is now.
/// Saved a moment later, so that not every step is written to the disk.
struct Sliding {
    path: Vec<String>,
    value: i64,
    saved: bool,
    /// The row, while the mouse holds its slider.
    held: Option<usize>,
}

/// A short message at the bottom of the window.
struct Said {
    text: String,
    /// What the Undo button does.
    undo: Option<Box<dyn FnOnce()>>,
}

use crate::config::words as path;

#[derive(Debug, Clone, PartialEq)]
enum EditTarget {
    /// A pin on the bar or in Start, and where it was when the edit began.
    Pin {
        bar: bool,
        at: usize,
        was: crate::pins::Pin,
    },
    /// By name: the list is sorted, so a rename moves profiles.
    Profile(String),
    WeatherCity,
    CustomColor,
    /// A number, and its limits.
    Number(Vec<String>, i64, i64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Nav(usize),
    /// The "Show bar" switch at the bottom of the sidebar.
    ShowBar,
    /// The search box at the top of the sidebar.
    Search,
    /// The message at the bottom, and the button on it.
    Said,
    Undo,
    /// Row index and the part of its control (segment, button...).
    Ctl(usize, i32),
}

/// Parts of a control that aren't one of several: the button that opens a
/// list, a slider, the number beside it, and what folds rows away.
const PICK: i32 = -1;
const SLIDE: i32 = -2;
const TYPE: i32 = -3;
const FOLD: i32 = -4;

/// A number that was changed is saved.
const TIMER_SLIDE: usize = 1;
/// The message at the bottom goes.
const TIMER_SAID: usize = 2;

struct Settings {
    hwnd: HWND,
    main: HWND,
    surface: Option<Surface>,
    dpi: u32,
    theme: Theme,
    cfg: Config,
    page: Page,
    rows: Vec<Row>,
    scroll: f32,
    coast: crate::anim::Coast,
    bar: crate::scrollbar::ScrollBar,
    content_h: f32,
    hover: Option<Hit>,
    hits: Vec<(RectF, Hit)>,
    tracking: bool,
    /// The hotkey being recorded, by config key.
    recording: Option<String>,
    /// A problem to show next to a hotkey (config key, text).
    hotkey_warn: Option<(String, String)>,
    /// `recording` and `hotkey_warn` as the rows show them.
    hotkey_shown: (Option<String>, Option<(String, String)>),
    /// A pin being renamed and the text typed so far.
    editing: Option<(EditTarget, crate::textbox::TextField)>,
    /// The monitor whose style the Bar page shows (its number), 0 for all.
    bar_monitor: usize,
    /// The left button went down in the rename field; moving selects.
    selecting: bool,
    size_px: (i32, i32),
    /// The settings search box, and whether it has the keyboard.
    search: crate::textbox::TextField,
    search_focus: bool,
    /// The last key went into the shortcut being recorded, so what it types
    /// is not for the search.
    recorded_key: bool,
    /// What the keyboard is on.
    focus: Option<Hit>,
    /// The folds that are open.
    open_folds: std::collections::HashSet<&'static str>,
    places: Vec<Place>,
    sliding: Option<Sliding>,
    said: Option<Said>,
    /// Rows to highlight after jumping from a search result (by title).
    flash: Vec<String>,
}

thread_local! {
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
    /// Keep the bars up while Settings is open (the sidebar switch).
    static SHOW_BAR: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// The open window's icon, or the last one's.
    static ICON: RefCell<Option<WindowIcon>> = const { RefCell::new(None) };
}

/// The gear on the settings window, for Windows' own window lists.
struct WindowIcon {
    hwnd: HWND,
    color: crate::render::Rgba,
    icons: Vec<HICON>,
}

impl WindowIcon {
    fn destroy_icons(&mut self) {
        for i in self.icons.drain(..) {
            unsafe {
                let _ = DestroyIcon(i);
            }
        }
    }
}

impl Drop for WindowIcon {
    fn drop(&mut self) {
        self.destroy_icons();
    }
}

/// The color of the gear that stands for `hwnd` if that is the settings window.
pub fn icon_color(hwnd: HWND) -> Option<crate::render::Rgba> {
    ICON.with(|i| {
        let i = i.borrow();
        i.as_ref().filter(|i| i.hwnd == hwnd).map(|i| i.color)
    })
}

/// Light or dark, or the accent color, may have changed: the open window and
/// its gear follow.
pub fn on_theme_changed(mode: crate::config::ThemeMode) {
    let theme = Theme::current(mode, false);
    let Some((hwnd, old)) = with_settings(|s| (s.hwnd, std::mem::replace(&mut s.theme, theme)))
    else {
        return;
    };
    set_icon(hwnd, theme.accent);
    if theme != old {
        crate::panel::dark_frame(hwnd, theme.dark);
        paint();
    }
}

/// Gives the window its gear in `color`, unless it has that one already.
fn set_icon(hwnd: HWND, color: crate::render::Rgba) {
    if icon_color(hwnd) == Some(color) {
        return;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let mut icons = Vec::new();
    for (kind, dips) in [(ICON_SMALL, 16), (ICON_BIG, 32)] {
        if let Some(i) = crate::gear::icon(dips * dpi / 96, color) {
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(kind as usize)),
                    Some(LPARAM(i.0 as isize)),
                );
            }
            icons.push(i);
        }
    }
    let new = WindowIcon { hwnd, color, icons };
    // The old icons go only now that the window has the new ones.
    drop(ICON.with(|i| i.replace(Some(new))));
}

pub fn is_open() -> bool {
    with_settings(|_| ()).is_some()
}

/// True while Settings is open with its "Show bar" switch on: the bars stay
/// visible so changes to their look can be seen as they are made.
pub fn keeps_bar() -> bool {
    SHOW_BAR.with(|c| c.get()) && is_open()
}

fn with_settings<R>(f: impl FnOnce(&mut Settings) -> R) -> Option<R> {
    SETTINGS.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Whether the window is open and `f` says yes to it.
fn holds(f: impl FnOnce(&mut Settings) -> bool) -> bool {
    with_settings(f) == Some(true)
}

/// Closes the settings window, if it is open.
pub fn close() {
    if let Some(h) = with_settings(|s| s.hwnd) {
        crate::util::post(h, WM_CLOSE, 0, 0);
    }
}

/// Opens the settings window, or brings it to the front.
pub fn open(main: HWND) {
    if let Some(h) = with_settings(|s| s.hwnd) {
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
        }
        crate::winlist::activate(h);
        return;
    }
    let _probe = crate::stats::probe("open settings");
    match create(main) {
        Ok(s) => {
            let hwnd = s.hwnd;
            SETTINGS.with(|c| *c.borrow_mut() = Some(s));
            SHOW_BAR.with(|c| c.set(true));
            crate::bar::reveal_all();
            with_settings(|s| s.rebuild());
            paint();
            unsafe {
                crate::trail::panel(hwnd, true);
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            crate::winlist::activate(hwnd);
        }
        Err(e) => tracing::error!("could not open settings: {e}"),
    }
}

fn open_page(main: HWND, page: Page) {
    open(main);
    with_settings(|s| s.set_page(page));
    paint();
}

/// Opens a page where the row that folds `fold` away is, with its rows shown.
fn open_fold(main: HWND, page: Page, fold: &'static str) {
    open(main);
    with_settings(|s| {
        s.set_page(page);
        s.open_folds.insert(fold);
        s.rebuild();
        if let Some(i) = s.rows.iter().position(|r| r.fold == Some(fold)) {
            s.show_row(i);
        }
    });
    paint();
}

/// The pins on the bar.
pub fn open_pins(main: HWND) {
    open_fold(main, Page::Bar, pages::BAR_PINS);
}

/// The sound rules for apps (from the mixer).
pub fn open_rules() {
    open_fold(crate::app::main_hwnd(), Page::Sound, pages::SOUND_RULES);
}

pub fn open_startup() {
    open_fold(crate::app::main_hwnd(), Page::SignIn, pages::STARTUP);
}

pub fn open_profiles() {
    open_page(crate::app::main_hwnd(), Page::Profiles);
}

/// Re-reads the config and repaints (it changed on disk, maybe by hand).
pub fn on_config_changed() {
    let open = with_settings(|s| {
        if let Ok(cfg) = Config::load() {
            s.cfg = cfg;
        }
        s.rebuild();
    });
    if open.is_some() {
        paint();
    }
}

/// pins.toml changed (a pin was added, removed or moved on the bar or in
/// Start): the rows list pins by position, so it is drawn again.
pub fn on_pins_changed() {
    if with_settings(|s| s.rebuild()).is_some() {
        paint();
    }
}

fn create(main: HWND) -> windows::core::Result<Settings> {
    let cfg = Config::load().unwrap_or_default();
    let theme = Theme::current(cfg.bar.theme, false);
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: LoadIconW(Some(instance.into()), windows::core::PCWSTR(1 as _))
                .or_else(|_| LoadIconW(None, IDI_APPLICATION))?,
            lpszClassName: util::pcwstr(&class),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // Open centered on the monitor under the pointer.
        let (_, work, dpi) = monitors::at(util::pointer());
        let s = dpi as f32 / 96.0;
        let (w, h) = (
            ((960.0 * s) as i32).min(work.right - work.left),
            ((700.0 * s) as i32).min(work.bottom - work.top),
        );
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            util::pcwstr(&class),
            w!("Beckon Settings"),
            WS_OVERLAPPEDWINDOW,
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        crate::panel::dark_frame(hwnd, theme.dark);
        set_icon(hwnd, theme.accent);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let size = (rc.right - rc.left, rc.bottom - rc.top);
        let dpi = GetDpiForWindow(hwnd).max(96);
        Ok(Settings::new(hwnd, main, cfg, dpi, size))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FooterPlace {
    Row,
    Popup,
    Hidden,
}

impl Settings {
    fn new(hwnd: HWND, main: HWND, cfg: Config, dpi: u32, size_px: (i32, i32)) -> Settings {
        Settings {
            hwnd,
            main,
            surface: None,
            dpi,
            theme: Theme::current(cfg.bar.theme, false),
            cfg,
            page: Page::Look,
            rows: Vec::new(),
            scroll: 0.0,
            coast: Default::default(),
            bar: Default::default(),
            content_h: 0.0,
            hover: None,
            hits: Vec::new(),
            tracking: false,
            recording: None,
            hotkey_warn: None,
            hotkey_shown: (None, None),
            editing: None,
            bar_monitor: 0,
            search: crate::textbox::TextField::new(""),
            search_focus: false,
            recorded_key: false,
            focus: None,
            open_folds: Default::default(),
            places: Vec::new(),
            sliding: None,
            said: None,
            flash: Vec::new(),
            selecting: false,
            size_px,
        }
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn rebuild(&mut self) {
        let on = match self.focus {
            Some(Hit::Ctl(i, part)) => self.rows.get(i).map(|r| (i, part, r.act.clone())),
            _ => None,
        };
        self.rows = self.build_rows();
        // The keyboard stays on its row, also when that moved.
        if let Some((i, part, act)) = on {
            let same = |r: &Row| act != Act::None && r.act == act;
            let now = match self.rows.get(i).is_some_and(same) {
                true => Some(i),
                false => self.rows.iter().position(same).or(Some(i)),
            };
            self.focus = now
                .filter(|i| self.rows.get(*i).is_some_and(|r| r.stop().is_some()))
                .map(|i| Hit::Ctl(i, part));
        }
        self.lay_out();
        self.hotkey_shown = (self.recording.clone(), self.hotkey_warn.clone());
    }

    /// What is searched for changed.
    fn search_changed(&mut self) {
        self.coast.stop();
        self.scroll = 0.0;
        self.rebuild();
    }

    fn scroll_by(&mut self, by: f32) {
        let to = self.scroll + by;
        self.scroll = to;
        self.clamp_scroll();
        if self.scroll != to {
            self.coast.stop(); // at the end
        }
    }

    fn clamp_scroll(&mut self) {
        let h = self.size_px.1 as f32 / self.scale();
        self.scroll = self.scroll.clamp(0.0, (self.content_h - h).max(0.0));
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, h)| *h)
    }

    fn set_page(&mut self, page: Page) {
        self.page = page;
        self.coast.stop();
        self.scroll = 0.0;
        self.search.clear();
        self.search_focus = false;
        self.flash.clear();
        self.focus = None;
        self.recording = None;
        self.hotkey_warn = None;
        self.editing = None;
        self.rebuild();
    }

    /// Re-reads config.toml after our own write, so the page shows what was saved.
    fn reload(&mut self) {
        if let Ok(cfg) = Config::load() {
            self.cfg = cfg;
        }
        self.rebuild();
    }
}

fn paint() {
    let ok = with_settings(|s| {
        s.rebuild_hotkeys();
        s.render()
    });
    if ok == Some(false) {
        crate::render::reset_gfx();
        with_settings(|s| s.surface = None);
    }
}

impl Settings {
    /// Hotkey rows show the recording as it goes, on every page that has them
    /// (Hotkeys, Profiles, search results).
    fn rebuild_hotkeys(&mut self) {
        let (recording, warn) = &self.hotkey_shown;
        if self.recording != *recording || self.hotkey_warn != *warn {
            self.rebuild();
        }
    }
}

/// Whether this WM_CHAR, typed with no text box in use, is the start of a
/// search: a space, Enter, Esc or Ctrl with a letter is not.
fn starts_search(ch: u32) -> bool {
    ch > 0x20 && ch != 0x7F
}

fn dip_point(lparam: LPARAM) -> Option<(f32, f32)> {
    with_settings(|m| crate::util::lparam_dip(lparam, m.scale()))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            let (w, h) = (
                (lparam.0 & 0xFFFF) as i32,
                ((lparam.0 >> 16) & 0xFFFF) as i32,
            );
            with_settings(|s| {
                s.size_px = (w, h);
                s.lay_out();
                s.clamp_scroll();
            });
            paint();
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            with_settings(|s| {
                s.dpi = ((wparam.0 & 0xFFFF) as u32).max(96);
                s.lay_out();
            });
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            mmi.ptMinTrackSize = POINT {
                x: (720.0 * s) as i32,
                y: (580.0 * s) as i32,
            };
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            paint();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SLIDE => {
            let _ = KillTimer(Some(hwnd), TIMER_SLIDE);
            save_slide();
            paint();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SAID => {
            let _ = KillTimer(Some(hwnd), TIMER_SAID);
            with_settings(|s| s.said = None);
            paint();
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = with_settings(|s| {
                let by = s.coast.step(hwnd)?;
                s.scroll_by(by);
                Some(())
            });
            if moved.flatten().is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = crate::util::wheel_delta(wparam);
            let by = with_settings(|s| {
                let by = s.coast.turn(hwnd, delta, -delta as f32 / 120.0 * 60.0);
                s.scroll_by(by);
                by
            });
            if by.is_some_and(|by| by != 0.0) {
                paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip_point(lparam) {
                let held = holds(|s| {
                    if !s.bar.press(x, y) {
                        return false;
                    }
                    s.coast.stop();
                    s.scroll = s.bar.drag(y).unwrap_or(s.scroll);
                    s.hover = None;
                    true
                });
                let slides = !held && holds(|s| s.slide_from(x, y));
                if slides && holds(|s| s.editing.is_some()) {
                    commit_edit();
                }
                if held || slides {
                    SetCapture(hwnd);
                    paint();
                    return LRESULT(0);
                }
                // The mouse takes over from the keyboard.
                if holds(|s| s.focus.take().is_some()) {
                    paint();
                }
                let in_search = holds(|s| {
                    if s.hit(x, y) != Some(Hit::Search) {
                        return false;
                    }
                    s.search_focus = true;
                    if crate::textbox::contains(&s.search, x, y) {
                        crate::textbox::mouse_down(&mut s.search, x);
                    }
                    true
                });
                if in_search {
                    paint();
                    return LRESULT(0);
                }
                let in_box = holds(|s| {
                    let Some((_, f)) = s.editing.as_mut() else {
                        return false;
                    };
                    if !crate::textbox::contains(f, x, y) {
                        return false;
                    }
                    crate::textbox::mouse_down(f, x);
                    s.selecting = true;
                    true
                });
                if in_box {
                    SetCapture(hwnd);
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let scale = with_settings(|s| s.scale()).unwrap_or(1.0);
            let on_text = |x, y| {
                with_settings(|s| {
                    let edited = s.editing.as_ref().map(|(_, f)| f);
                    [Some(&s.search), edited]
                        .into_iter()
                        .flatten()
                        .any(|f| crate::textbox::contains(f, x, y))
                })
                .unwrap_or(false)
            };
            if crate::util::text_cursor(hwnd, lparam, scale, on_text) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            let slid = end_slide();
            if with_settings(|s| {
                s.selecting = false;
                s.bar.release()
            }) == Some(true)
                || slid
            {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(lparam) {
                let selected = holds(|s| {
                    if let Some(to) = s.bar.drag(y) {
                        s.scroll = to;
                        return true;
                    }
                    if s.slide_to(x) {
                        return true;
                    }
                    if !s.selecting {
                        return false;
                    }
                    if let Some((_, f)) = s.editing.as_mut() {
                        crate::textbox::mouse_drag(f, x);
                    }
                    true
                });
                if selected {
                    paint();
                    return LRESULT(0);
                }
                let changed = holds(|s| {
                    if !s.tracking {
                        s.tracking = crate::util::track_leave(hwnd);
                    }
                    let h = s.hit(x, y);
                    let bar = s.bar.hover(Some((x, y)));
                    std::mem::replace(&mut s.hover, h) != h || bar
                });
                if changed {
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_settings(|s| {
                s.tracking = false;
                s.hover = None;
                s.bar.hover(None);
            });
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if holds(|s| s.bar.release()) {
                let _ = ReleaseCapture();
                with_settings(|s| {
                    s.tracking = crate::util::track_leave_after_drag(hwnd);
                    if !s.tracking {
                        s.bar.hover(None);
                    }
                });
                paint();
                return LRESULT(0);
            }
            if holds(|s| s.sliding.as_ref().is_some_and(|d| d.held.is_some())) {
                // Saves it, see WM_CAPTURECHANGED.
                let _ = ReleaseCapture();
                paint();
                return LRESULT(0);
            }
            if holds(|s| std::mem::take(&mut s.selecting)) {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            if let Some((x, y)) = dip_point(lparam) {
                let hit = with_settings(|s| s.hit(x, y)).flatten();
                match hit {
                    Some(h) => click(h),
                    None => {
                        if holds(|s| s.editing.is_some()) {
                            commit_edit();
                            with_settings(|s| s.rebuild());
                            paint();
                        }
                        if holds(|s| s.recording.take().is_some()) {
                            paint();
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN
            if VIRTUAL_KEY(wparam.0 as u16) == VK_F
                && down(VK_CONTROL)
                && holds(|s| s.recording.is_none()) =>
        {
            if holds(|s| s.editing.is_some()) {
                commit_edit();
            }
            with_settings(|s| {
                s.editing = None;
                s.search_focus = true;
                s.search.select_all();
                s.rebuild();
            });
            paint();
            LRESULT(0)
        }
        WM_KEYDOWN if holds(|s| s.search_focus) => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let edited = with_settings(|s| crate::textbox::key(&mut s.search, vk, true)).flatten();
            match edited {
                Some(changed) => {
                    if changed {
                        with_settings(|s| {
                            s.search_changed();
                        });
                    }
                }
                None if vk == VK_ESCAPE => with_settings(|s| {
                    if s.search.as_str().is_empty() {
                        s.search_focus = false;
                    }
                    s.search.clear();
                    s.search_changed();
                })
                .unwrap_or(()),
                // On to what was found.
                None if vk == VK_DOWN => {
                    with_settings(|s| s.step_row(false));
                }
                None if vk == VK_TAB => {
                    with_settings(|s| s.step_focus(down(VK_SHIFT)));
                }
                None => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            paint();
            LRESULT(0)
        }
        WM_CHAR if holds(|s| s.search_focus) => {
            let ch = wparam.0 as u32;
            let changed = holds(|s| crate::textbox::char_in(&mut s.search, ch));
            if changed {
                with_settings(|s| {
                    s.search_changed();
                });
            }
            paint();
            LRESULT(0)
        }
        WM_KEYDOWN if holds(|s| s.editing.is_some()) => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let edited = with_settings(|s| {
                let (_, f) = s.editing.as_mut()?;
                crate::textbox::key(f, vk, true)
            })
            .flatten();
            if edited.is_some() {
                paint();
                return LRESULT(0);
            }
            if vk == VK_RETURN {
                commit_edit();
            } else if vk == VK_ESCAPE {
                with_settings(|s| s.editing = None);
            } else {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            with_settings(|s| s.rebuild());
            paint();
            LRESULT(0)
        }
        WM_CHAR if holds(|s| s.editing.is_some()) => {
            let ch = wparam.0 as u32;
            with_settings(|s| {
                s.editing
                    .as_mut()
                    .map(|(_, f)| crate::textbox::char_in(f, ch))
            });
            paint();
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let recorded = record_key(vk);
            with_settings(|s| s.recorded_key = recorded);
            if recorded {
                paint();
                return LRESULT(0);
            }
            if msg == WM_KEYDOWN && focus_key(vk) {
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // Typing anywhere else starts a search.
        WM_CHAR => {
            let ch = wparam.0 as u32;
            let typed = holds(|s| {
                if s.recording.is_some() || s.recorded_key || !starts_search(ch) {
                    return false;
                }
                s.search_focus = true;
                s.search.select_all();
                if crate::textbox::char_in(&mut s.search, ch) {
                    s.search_changed();
                }
                true
            });
            if typed {
                paint();
            }
            LRESULT(0)
        }
        WM_SYSCHAR | WM_SYSKEYUP if holds(|s| s.recording.is_some()) => LRESULT(0),
        WM_DESTROY => {
            crate::trail::note("Settings closes");
            save_slide();
            SETTINGS.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    *s = None;
                }
            });
            // Its icons go. That this was the settings window is still to be
            // known until the window list has noticed that it is gone.
            ICON.with(|i| {
                if let Some(i) = i.borrow_mut().as_mut() {
                    i.destroy_icons();
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page, to look at.
    #[test]
    #[ignore]
    fn pictures() {
        let size = (960.0, 700.0);
        use crate::config::ThemeMode;
        for mode in [ThemeMode::Dark, ThemeMode::Black, ThemeMode::Light] {
            let dark = mode == ThemeMode::Dark;
            let mut s = Settings::new(
                HWND::default(),
                HWND::default(),
                Config {
                    bar: crate::config::Bar {
                        theme: mode,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                96,
                (size.0 as i32, size.1 as i32),
            );
            s.theme = Theme::current(mode, false);
            for (page, label, _) in PAGES {
                s.set_page(page);
                s.focus = (page == Page::Bar).then_some(Hit::Ctl(2, 0));
                let name = format!("settings-{label}-{mode:?}");
                crate::render::picture::save(&name, size, 0, |p| s.draw(p, size));
                if !dark {
                    break;
                }
            }
        }
        // The narrowest window, with large text, everything open and a message.
        let size = (720.0, 1400.0);
        crate::render::set_ui(1.5, 1.0, 20.0);
        let mut s = Settings::new(
            HWND::default(),
            HWND::default(),
            Config::default(),
            96,
            (size.0 as i32, size.1 as i32),
        );
        s.theme = Theme::current(crate::config::ThemeMode::Dark, false);
        s.open_folds = ["previews", BAR_PINS, "footer", "menu sections", STARTUP]
            .into_iter()
            .collect();
        s.said = Some(Said {
            text: "Removed Steam".into(),
            undo: Some(Box::new(|| {})),
        });
        for page in [Page::Bar, Page::Menu, Page::Look, Page::Keyboard] {
            s.set_page(page);
            s.focus = Some(Hit::Undo);
            let name = format!("settings-large-{page:?}");
            crate::render::picture::save(&name, size, 0, |p| s.draw(p, size));
        }
        for c in "volume".chars() {
            crate::textbox::char_in(&mut s.search, c as u32);
        }
        s.search_changed();
        s.search_focus = true;
        crate::render::picture::save("settings-large-search", size, 0, |p| s.draw(p, size));
    }

    #[test]
    fn a_row_is_found_by_the_words_on_its_buttons() {
        let r = row("Backup", "", buttons(&["Export…", "Import…"]), Act::None);
        assert!(on_button(&r, "export") && on_button(&r, "imp"));
        assert!(!on_button(&r, "port") && !on_button(&r, "backup"));
        assert!(!on_button(&note("Export", ""), "export"));
    }
}
