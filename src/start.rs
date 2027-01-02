//! The start menu: opens above the Beckon button with pinned shortcuts, all
//! apps, a search box and a power button. Pins live in pins.toml.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::icons::{for_shortcut, shortcut_glyph};
use crate::pins::{self, Pin, Pins};
use crate::render::{Painter, RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::{apps, rank, search, util, winlist};

const CLASS: &str = "Beckon.Start";
const TIMER_CARET: usize = 1;
const TIMER_LAPSE: usize = 2;
/// Fires when a dragged pin has rested near a slot's edge long enough to move.
const TIMER_DRAG: usize = 3;
/// How long a dragged pin must rest near a slot's edge before the pins shift,
/// so passing over an edge on the way to a pin's middle doesn't move anything.
const DRAG_DWELL: std::time::Duration = std::time::Duration::from_millis(250);
const WM_START_REACTIVATE: u32 = WM_APP + 31;

const PAD: f32 = 20.0;
const SEARCH_H: f32 = 38.0;
const HEADER_H: f32 = 30.0;
/// Columns of pins, and beside All apps.
const COLS: usize = 6;
const WIDE_COLS: usize = 5;
/// Side by side, Start is this wide, or as much as fits down to the least.
const WIDE: f32 = 900.0;
const WIDE_LEAST: f32 = 760.0;
/// How much of the width the pins get then, and the gap to All apps.
const WIDE_PINS: f32 = 0.63;
const WIDE_GAP: f32 = 24.0;
const FOOTER_H: f32 = 60.0;

fn tile_h() -> f32 {
    84.0 * crate::render::density()
}
fn row_h() -> f32 {
    36.0 * crate::render::density()
}
fn letter_h() -> f32 {
    30.0 * crate::render::density()
}
fn result_h() -> f32 {
    42.0 * crate::render::density()
}

/// A row of what was used last: a name over what it is.
fn recent_h() -> f32 {
    let lines = 36.0 * crate::render::text_scale().max(1.0) + 8.0;
    lines * crate::render::density()
}
/// Rows of them that always get a place, and the most.
const RECENT_LEAST: usize = 2;
const RECENT_MOST: usize = 4;
const RECENT_COLS: usize = 2;

/// Something used lately.
#[derive(Debug, Clone)]
struct Recent {
    what: RecentKind,
    title: String,
    detail: String,
    /// Its name in `learn`.
    key: String,
}

#[derive(Debug, Clone)]
enum RecentKind {
    App(apps::App),
    Found(crate::find::Found),
}

/// Files that were used, by their name in `learn`: the path as it is spelled
/// on the disk, or None when it is gone. Looked up on another thread, as a
/// drive can take its time.
static FILES: std::sync::Mutex<std::collections::BTreeMap<String, Option<String>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
const WM_START_FILES: u32 = WM_APP + 32;

/// Whether `key` is a file's path on a drive of this PC. Programs are not:
/// those that are apps are known as such.
fn is_document(key: &str) -> bool {
    let drive = key.as_bytes().get(1..3) == Some(b":\\");
    let program = [".exe", ".lnk", ".msc", ".cpl", ".bat", ".cmd"];
    drive && !program.iter().any(|e| key.ends_with(e))
}

/// "today", "yesterday", "5 days ago".
fn days_text(days: i64) -> String {
    match days {
        ..=0 => "today".into(),
        1 => "yesterday".into(),
        n => format!("{n} days ago"),
    }
}

/// What was used last and isn't pinned in Start, newest first.
fn recent(pins: &Pins, apps: &[apps::App]) -> Vec<Recent> {
    let files = FILES.lock().map(|f| f.clone()).unwrap_or_default();
    let most = RECENT_MOST * RECENT_COLS;
    let named = |(key, last): (String, u64)| {
        let when = days_text(crate::calendar::days_ago(last));
        let app = apps.iter().find(|a| a.target.eq_ignore_ascii_case(&key));
        if let Some(a) = app {
            if pins.start_pins_of(a).next().is_some() {
                return None;
            }
            return Some(Recent {
                what: RecentKind::App(a.clone()),
                title: a.name.clone(),
                detail: format!("App, {when}"),
                key,
            });
        }
        let found = match files.get(&key) {
            Some(path) => {
                let path = path.clone()?;
                let name = std::path::Path::new(&path).file_name()?;
                crate::find::Found::File {
                    name: name.to_string_lossy().into_owned(),
                    folder: false,
                    path,
                }
            }
            None => crate::find::setting_at(&key)?,
        };
        let target = match &found {
            crate::find::Found::File { path, .. } => path,
            _ => &key,
        };
        if pins.is_start_pinned(target) {
            return None;
        }
        Some(Recent {
            title: found.title().into(),
            detail: format!("{}, {when}", found.subtitle()),
            what: RecentKind::Found(found),
            key,
        })
    };
    let all = crate::learn::latest().into_iter();
    all.filter_map(named).take(most).collect()
}

/// Looks up the files used last; `hwnd` is told when that changed anything.
fn look_up_files(hwnd: HWND) {
    let keys: Vec<String> = crate::learn::latest()
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| is_document(k))
        .take(20)
        .collect();
    let hwnd = hwnd.0 as isize;
    let _ = std::thread::Builder::new()
        .name("beckon-recent".into())
        .spawn(move || {
            let on_disk = |key: &String| {
                let path = std::fs::canonicalize(key).ok()?;
                let path = path.to_string_lossy();
                // A mapped drive comes back as its share.
                Some(match path.strip_prefix(r"\\?\UNC\") {
                    Some(share) => format!(r"\\{share}"),
                    None => path.strip_prefix(r"\\?\").unwrap_or(&path).into(),
                })
            };
            let found = keys.into_iter().map(|k| (k.clone(), on_disk(&k))).collect();
            let changed = FILES
                .lock()
                .is_ok_and(|mut f| std::mem::replace(&mut *f, found) != *f);
            if changed {
                util::post(util::isize_to_hwnd(hwnd), WM_START_FILES, 0, 0);
            }
        });
}

/// A search result.
#[derive(Debug, Clone)]
enum Res {
    Pin(usize),
    App(usize),
    Window(isize),
    Command(Cmd),
    /// A file, browser tab or Settings page, by index into `found`.
    Found(usize),
}

/// A row of the results.
#[derive(Debug, Clone)]
struct Line {
    res: Res,
    title: String,
    /// Dimmed, after the title: a file's folder, a window's app.
    detail: String,
    /// At the right end: what it is.
    kind: &'static str,
}

impl Line {
    /// Whether this is still the same thing after a rebuild.
    fn same(&self, other: &Line) -> bool {
        self.title == other.title && self.detail == other.detail && self.kind == other.kind
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    Settings,
    BeckonSettings,
    TaskManager,
}

const COMMANDS: [(Cmd, &str); 3] = [
    (Cmd::Settings, "Settings"),
    (Cmd::BeckonSettings, "Beckon settings"),
    (Cmd::TaskManager, "Task Manager"),
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Pin(usize),
    App(usize),
    /// Something used last.
    Recent(usize),
    /// A letter heading in All apps (opens the letter grid).
    Letter,
    Jump(char),
    Result(usize),
    User,
    Footer(crate::footer::Item),
    /// The ☰ button beside the footer icons.
    Menu,
    /// A now-playing row, by media id: open the player app, or a media button.
    MediaApp(u64),
    Media(u64, crate::media::Cmd),
    /// A shortcut inside the open pin folder, by index.
    FolderItem(usize),
    /// The open pin folder's panel (absorbs clicks between its items).
    FolderPanel,
}

/// One now-playing row, and how many show at most.
const MEDIA_H: f32 = 56.0;
const MEDIA_MAX: usize = 3;
/// Where the shortcuts start in an open pin folder.
const FOLDER_TOP: f32 = 48.0;

/// Where the pins and apps, or the results, start.
const BODY_TOP: f32 = PAD + SEARCH_H + 12.0;

/// What `Start::draw` put where.
#[derive(Default)]
struct Drawn {
    rects: Rects,
    /// Height of all of All apps.
    content_h: f32,
    bar: crate::scrollbar::ScrollBar,
    folder: Option<RectF>,
}

#[derive(Default)]
struct Rects {
    pins: Vec<RectF>,
    grid: RectF,
    list: RectF,
    items: Vec<(RectF, Hit)>,
}

struct Press {
    pin: usize,
    x: f32,
    y: f32,
    dragging: bool,
    /// Slot the pin would land in.
    to: usize,
    /// The pin it is held over, to make a folder with (or add to that folder).
    onto: Option<usize>,
    /// A slot the pointer rests near the edge of, since when, and where the
    /// pointer was then (moving on restarts the wait).
    pending: Option<(usize, std::time::Instant, f32, f32)>,
}

/// A press on a shortcut inside the open folder; dragged out, it leaves it.
struct FolderPress {
    item: usize,
    x: f32,
    y: f32,
    dragging: bool,
}

struct Start {
    hwnd: HWND,
    /// The window in front before this opened.
    previous: HWND,
    main: HWND,
    surface: Option<Surface>,
    dpi: u32,
    theme: Theme,
    visible: bool,
    opened_at: u64,
    tracking: bool,
    caret_on: bool,
    work: RECT,
    size_px: (i32, i32),
    pins: Pins,
    apps: Vec<apps::App>,
    recent: Vec<Recent>,
    /// The pins are beside All apps, rather than above.
    wide: bool,
    /// How many rows of pins fit then.
    wide_rows: usize,
    query: crate::textbox::TextField,
    results: Vec<Line>,
    /// Files, tabs and Settings pages for the current results.
    found: Vec<crate::find::Found>,
    /// The worker's latest files and tabs, the request they answer, and its query.
    late: crate::find::Late,
    /// The order of the now-playing rows while the menu is open.
    media: crate::media::Order,
    search: crate::config::Search,
    selected: usize,
    /// What the arrow keys are on while nothing is typed: a pin, an app, or a
    /// shortcut in the open folder.
    focus: Option<Hit>,
    /// What the left button went down on. A result with its line: others may
    /// come in meanwhile.
    down: Option<(Hit, Option<Line>)>,
    scroll: f32,
    coast: crate::anim::Coast,
    /// The bar beside All apps.
    bar: crate::scrollbar::ScrollBar,
    /// Turning of the wheel that didn't make a whole row yet.
    wheel_part: f32,
    content_h: f32,
    /// First shown search result, and how many fit.
    first_result: usize,
    results_fit: usize,
    /// First shown row of the pinned grid, and of the open pin folder.
    pin_row: usize,
    folder_row: usize,
    jump: bool,
    confirm: crate::footer::Confirm,
    footer: Vec<crate::footer::Item>,
    /// Items in the ☰ pop-up; no ☰ button when empty.
    popup: Vec<crate::footer::Item>,
    opts: crate::config::Start,
    rename: Option<(usize, crate::textbox::TextField)>,
    /// The left button went down in the text box; moving selects.
    selecting: bool,
    hover: Option<Hit>,
    press: Option<Press>,
    /// The pin folder open over the grid, by index into `pins.start`.
    folder: Option<usize>,
    folder_press: Option<FolderPress>,
    folder_rect: Option<RectF>,
    rects: Rects,
    user_name: String,
    user_pic: Option<String>,
}

thread_local! {
    static START: RefCell<Option<Start>> = const { RefCell::new(None) };
}

fn with_start<R>(f: impl FnOnce(&mut Start) -> R) -> Option<R> {
    START.with(|m| m.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn is_visible() -> bool {
    with_start(|m| m.visible).unwrap_or(false)
}

/// The start menu's window, once it was made.
pub fn window() -> Option<HWND> {
    with_start(|m| m.hwnd)
}

pub fn repaint_if_visible() {
    if is_visible() {
        paint();
    }
}

/// Called when the app list finished loading.
pub fn on_apps_ready() {
    let shown = with_start(|m| {
        if m.visible {
            m.apps = apps::all();
            m.refresh_recent();
            // They are counted by their place in the list.
            m.focus = m.focus.filter(|f| !matches!(f, Hit::App(_)));
            m.down = None;
            m.rebuild_results();
        }
        m.visible
    });
    if shown == Some(true) {
        paint();
    }
}

/// Types `c` into the search box (typing on the desktop starts a search).
pub fn type_char(c: char) {
    let shown = with_start(|m| {
        if !m.visible {
            return false;
        }
        m.rename = None;
        m.query.type_char(c);
        m.caret_on = true;
        m.jump = false;
        m.focus = None;
        m.rebuild_results();
        true
    });
    if shown == Some(true) {
        paint();
    }
}

thread_local! {
    /// The next opening goes right at the pointer instead of centered.
    static AT_POINTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes the next `toggle` open the menu at its point (the Windows key's
/// "at the pointer" setting) rather than centered on the monitor.
pub fn set_at_pointer(on: bool) {
    AT_POINTER.with(|c| c.set(on));
}

/// Opens the start menu from `at` (the Beckon button's inner edge), or closes it.
pub fn toggle(at: POINT, cfg: &crate::config::Config, main: HWND) {
    if is_visible() {
        hide();
        return;
    }
    let _probe = crate::stats::probe("open start menu");
    if START.with(|m| m.borrow().is_none()) {
        match create(main) {
            Ok(s) => START.with(|m| *m.borrow_mut() = Some(s)),
            Err(e) => {
                tracing::error!("could not create start menu: {e}");
                return;
            }
        }
    }
    crate::menu::hide();
    apps::ensure_loaded(main);
    apps::take_ready();
    let theme = Theme::current(cfg.bar.theme, true);
    let hwnd = with_start(|m| {
        m.previous = unsafe { GetForegroundWindow() };
        m.theme = theme;
        m.pins = Pins::load();
        m.apps = apps::all();
        m.query.clear();
        m.results.clear();
        m.selected = 0;
        m.focus = None;
        m.down = None;
        m.first_result = 0;
        m.pin_row = 0;
        m.coast.stop();
        m.scroll = 0.0;
        m.jump = false;
        m.confirm.clear();
        let (row, popup) = crate::footer::lists(&cfg.footer);
        m.footer = crate::footer::items(&row);
        m.popup = crate::footer::items(&popup);
        m.opts = cfg.start.clone();
        m.search = cfg.search.clone();
        m.found.clear();
        m.late.clear();
        m.media = crate::media::Order::now();
        m.rename = None;
        m.hover = None;
        m.press = None;
        m.folder = None;
        m.folder_press = None;
        m.caret_on = true;
        m.place(at);
        m.refresh_recent();
        if m.wide && m.opts.recent {
            look_up_files(m.hwnd);
        }
        m.hwnd
    });
    let Some(hwnd) = hwnd else { return };
    crate::panel::dark_frame(hwnd, theme.dark);
    crate::panel::dress(hwnd);
    paint();
    let (motion, dpi) = with_start(|m| {
        m.visible = true;
        m.opened_at = util::now_ms();
        (m.surface.as_ref().map(Surface::motion), m.dpi)
    })
    .unwrap_or((None, 96));
    let rise = crate::panel::rise_dressed(hwnd, at.y, dpi);
    crate::panel::show(hwnd, SW_SHOW, motion, rise, crate::anim::PANEL_IN_MS);
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_CARET, 530, None);
    }
    crate::panel::focus(hwnd);
}

pub fn hide() {
    crate::app::schedule_trim();
    let shown = with_start(|m| {
        let was = m.visible;
        m.visible = false;
        was.then(|| (m.hwnd, m.surface.as_ref().map(Surface::motion)))
    })
    .flatten();
    if let Some((h, motion)) = shown {
        apps::invalidate();
        let _ = unsafe { KillTimer(Some(h), TIMER_CARET) };
        crate::panel::hide(h, motion);
    }
}

fn create(main: HWND) -> windows::core::Result<Start> {
    unsafe {
        util::register_class(CLASS, Some(wndproc), Default::default())?;
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP | WS_EX_ACCEPTFILES,
            util::pcwstr(&class),
            w!("Beckon Start"),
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
        DragAcceptFiles(hwnd, true);
        Ok(Start::new(hwnd, main))
    }
}

/// Where the arrow keys (and Tab, Page, Home, End) go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Go {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    /// Tab, and Shift+Tab.
    Next,
    Back,
}

/// `at` moved by `by` in a list of `n`: around its end, or up to it.
fn step(at: usize, by: isize, n: usize, wrap: bool) -> usize {
    if n == 0 {
        return 0;
    }
    let to = at as isize + by;
    if wrap {
        to.rem_euclid(n as isize) as usize
    } else {
        to.clamp(0, n as isize - 1) as usize
    }
}

/// From cell `at` of a grid of `n` cells, `cols` wide. None: out of the grid,
/// over its upper or lower end.
fn grid_step(at: usize, n: usize, cols: usize, go: Go) -> Option<usize> {
    let last = n.checked_sub(1)?;
    match go {
        Go::Left => Some(at.saturating_sub(1)),
        Go::Right => Some((at + 1).min(last)),
        Go::Back => at.checked_sub(1),
        Go::Next => (at < last).then_some(at + 1),
        Go::Up => at.checked_sub(cols),
        // The last row may be shorter.
        Go::Down if at / cols < last / cols => Some((at + cols).min(last)),
        Go::Down | Go::PageDown => None,
        Go::Home | Go::PageUp => Some(0),
        Go::End => Some(last),
    }
}

fn letter_of(name: &str) -> char {
    name.chars()
        .next()
        .filter(|c| c.is_alphabetic())
        .map_or('#', |c| c.to_uppercase().next().unwrap_or(c))
}

impl Start {
    fn new(hwnd: HWND, main: HWND) -> Start {
        let (user_name, user_pic) = crate::user::current();
        Start {
            hwnd,
            previous: HWND::default(),
            main,
            surface: None,
            dpi: 96,
            theme: Theme::current(crate::config::ThemeMode::System, true),
            visible: false,
            opened_at: 0,
            tracking: false,
            caret_on: true,
            work: RECT::default(),
            size_px: (0, 0),
            pins: Pins::default(),
            apps: Vec::new(),
            recent: Vec::new(),
            wide: false,
            wide_rows: 1,
            query: Default::default(),
            results: Vec::new(),
            found: Vec::new(),
            late: Default::default(),
            media: Default::default(),
            search: crate::config::Search::default(),
            selected: 0,
            focus: None,
            down: None,
            scroll: 0.0,
            coast: Default::default(),
            bar: Default::default(),
            wheel_part: 0.0,
            content_h: 0.0,
            first_result: 0,
            results_fit: 1,
            pin_row: 0,
            folder_row: 0,
            jump: false,
            confirm: crate::footer::Confirm::default(),
            footer: Vec::new(),
            popup: Vec::new(),
            opts: crate::config::Start::default(),
            rename: None,
            selecting: false,
            hover: None,
            press: None,
            folder: None,
            folder_press: None,
            folder_rect: None,
            rects: Rects::default(),
            user_name,
            user_pic,
        }
    }

    /// Reads again what was used last.
    fn refresh_recent(&mut self) {
        self.recent = if self.wide && self.opts.recent {
            recent(&self.pins, &self.apps)
        } else {
            Vec::new()
        };
        if matches!(self.focus, Some(Hit::Recent(_))) {
            self.focus = None;
        }
    }

    /// Columns of pins.
    fn cols(&self) -> usize {
        if self.wide {
            WIDE_COLS
        } else {
            COLS
        }
    }

    /// Whether the pins go beside the apps in a menu `w` DIPs wide.
    fn goes_wide(&self, w: f32) -> bool {
        self.opts.side_by_side
            && w >= WIDE_LEAST * crate::render::text_scale().min(1.2)
            && self.shows("pinned")
            && self.shows("all_apps")
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    /// Sizes the window and puts it next to `at`, above it on the lower half of the screen.
    fn place(&mut self, at: POINT) {
        unsafe {
            let mon = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
            if let Some(work) = crate::monitors::work_area(mon) {
                self.work = work;
            }
            self.dpi = crate::monitors::dpi(mon);
        }
        let s = self.scale();
        let gap = (10.0 * s) as i32;
        let room = self.work.right - self.work.left - 2 * gap;
        let width = self.opts.width.clamp(420, 1200) as f32;
        let fits = |w: f32| ((w * s).round() as i32).min(room);
        let wp = fits(width.max(WIDE));
        self.wide = self.goes_wide(wp as f32 / s);
        let wp = if self.wide { wp } else { fits(width) };
        let avail = (self.work.bottom - self.work.top) - 2 * gap;
        let hp = ((self.opts.height.clamp(400, 1200) as f32 * s).round() as i32).min(avail);
        let mid = (self.work.top + self.work.bottom) / 2;
        let above = at.y > mid;
        // Centered on the monitor, unless the Windows key is set to open it at the pointer.
        let left = if AT_POINTER.with(|c| c.replace(false)) {
            at.x - wp / 2
        } else {
            self.work.left + ((self.work.right - self.work.left) - wp) / 2
        };
        let x = util::keep_inside(left, wp, self.work.left, self.work.right, gap);
        let top = if above { at.y - gap - hp } else { at.y + gap };
        let y = util::keep_inside(top, hp, self.work.top, self.work.bottom, gap);
        self.size_px = (wp, hp);
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, wp, hp, SWP_NOACTIVATE);
        }
    }

    /// Whether the menu has a section, without anything typed.
    fn shows(&self, section: &str) -> bool {
        self.opts.sections.iter().any(|x| x == section)
    }

    fn size_dips(&self) -> (f32, f32) {
        let s = self.scale();
        (self.size_px.0 as f32 / s, self.size_px.1 as f32 / s)
    }

    /// The box being typed in: the rename field while renaming a pin, else search.
    fn field_mut(&mut self) -> &mut crate::textbox::TextField {
        match self.rename.as_mut() {
            Some((_, t)) => t,
            None => &mut self.query,
        }
    }

    fn field(&self) -> &crate::textbox::TextField {
        match self.rename.as_ref() {
            Some((_, t)) => t,
            None => &self.query,
        }
    }

    /// After an edit: show the caret, and search again unless renaming.
    fn text_changed(&mut self, renaming: bool) {
        self.caret_on = true;
        if !renaming {
            self.jump = false;
            self.focus = None;
            self.rebuild_results();
        }
    }

    fn rebuild_results(&mut self) {
        let q = self.query.trim().to_string();
        self.results.clear();
        self.found.clear();
        self.selected = 0;
        self.first_result = 0;
        self.late.ask(&q, self.hwnd, &self.search);
        if q.is_empty() {
            return;
        }
        let mut scored: Vec<(u32, Line)> = Vec::new();
        let mut add = |score: u32, res: Res, title: &str, detail: String, kind: &'static str| {
            let title = title.to_string();
            let line = Line {
                res,
                title,
                detail,
                kind,
            };
            scored.push((score, line));
        };
        let none = String::new;
        for (i, p) in self.pins.start.iter().enumerate() {
            if p.group {
                continue; // a folder opens on click; its apps are found as apps
            }
            if let Some(sc) = rank::pin(&q, p, &self.apps) {
                add(sc, Res::Pin(i), &p.name, none(), "Pinned");
            }
        }
        for w in rank::windows(&q, &self.apps, self.previous, || {}) {
            let res = Res::Window(w.info.hwnd.0 as isize);
            add(w.score, res, &w.info.title, w.app, "Window");
        }
        for (i, a) in self.apps.iter().enumerate() {
            let listed = |p: &crate::pins::Pin| !p.group && search::score(&q, &p.name).is_some();
            if self.pins.start_pins_of(a).any(listed) {
                continue; // already listed as a pin (a renamed one may not be)
            }
            if let Some(sc) = rank::app(&q, a) {
                add(sc, Res::App(i), &a.name, none(), "App");
            }
        }
        for (c, name) in COMMANDS {
            // Typed commands ("quit", "lock") beat files that share the word.
            if let Some(sc) = rank::command(&q, name) {
                add(sc, Res::Command(c), name, none(), "Command");
            }
        }
        let mut found: Vec<(u32, crate::find::Found)> = if self.search.settings {
            crate::find::settings(&q)
        } else {
            Vec::new()
        };
        found.extend(crate::find::answer(&q));
        found.extend(self.late.found.iter().cloned());
        for (sc, f) in found {
            let kind = match &f {
                crate::find::Found::File { folder: true, .. } => "Folder",
                crate::find::Found::File { .. } => "File",
                crate::find::Found::Tab { .. } => "Tab",
                crate::find::Found::Setting { kind, .. } => kind,
                crate::find::Found::Answer { .. } => "Enter copies",
            };
            let (title, detail) = match &f {
                crate::find::Found::File { .. } => (f.title().to_string(), f.subtitle()),
                crate::find::Found::Answer { expr, value } => (format!("{expr} {value}"), none()),
                _ => (f.title().to_string(), none()),
            };
            let res = Res::Found(self.found.len());
            add(sc + f.boost(), res, &title, detail, kind);
            self.found.push(f);
        }
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        self.results = scored.into_iter().take(30).map(|(_, l)| l).collect();
    }

    /// Whether the pins and apps show, rather than results.
    fn browsing(&self) -> bool {
        self.query.trim().is_empty()
    }

    /// Goes through the results: a row or a page, or around the end (`wrap`).
    fn step_result(&mut self, by: isize, wrap: bool) {
        self.selected = step(self.selected, by, self.results.len(), wrap);
        self.show_selected();
    }

    /// Goes to another pin or app, or shortcut of the open folder.
    fn move_focus(&mut self, go: Go) {
        self.jump = false;
        let folder = self.folder.and_then(|f| self.pins.start.get(f));
        if let Some(n) = folder.map(|f| f.items.len()) {
            let cols = self.folder_grid(n).0;
            let at = match self.focus {
                Some(Hit::FolderItem(j)) => grid_step(j, n, cols, go).unwrap_or(j),
                _ => 0,
            };
            self.focus = (n > 0).then_some(Hit::FolderItem(at.min(n.saturating_sub(1))));
            self.show_focus();
            return;
        }
        let pins = if self.grid_rows() > 0 {
            self.pins.start.len()
        } else {
            0
        };
        let has_apps = self.shows("all_apps");
        let apps = if has_apps { self.apps.len() } else { 0 };
        let page = ((self.rects.list.h / row_h()) as isize - 1).max(1);
        let first = if pins > 0 { Hit::Pin(0) } else { Hit::App(0) };
        let cols = self.cols();
        // As many as were drawn.
        let recent = self.recent_shown();
        let app = (apps > 0).then(|| Hit::App(self.first_app_shown()));
        let right_edge =
            |i: usize, n: usize, cols: usize| (i + 1).is_multiple_of(cols) || i + 1 == n;
        self.focus = match self.focus {
            // Side by side, Left and Right go over to the other side.
            Some(Hit::Pin(i)) if self.wide && go == Go::Right && right_edge(i, pins, cols) => {
                app.or(Some(Hit::Pin(i)))
            }
            Some(Hit::Recent(i))
                if go == Go::Right && right_edge(i, recent, RECENT_COLS) && app.is_some() =>
            {
                app
            }
            Some(Hit::App(_)) if self.wide && go == Go::Left => Some(first),
            Some(Hit::Pin(i))
                if recent > 0
                    && matches!(go, Go::Down | Go::Next | Go::PageDown)
                    && grid_step(i, pins, cols, go).is_none() =>
            {
                Some(Hit::Recent(0))
            }
            Some(Hit::Recent(i)) if i < recent => match grid_step(i, recent, RECENT_COLS, go) {
                Some(to) => Some(Hit::Recent(to)),
                None if matches!(go, Go::Up | Go::Back) => pins.checked_sub(1).map(Hit::Pin),
                None => app.or(Some(Hit::Recent(i))),
            },
            Some(Hit::App(0)) if recent > 0 && go == Go::Back => Some(Hit::Recent(recent - 1)),
            Some(Hit::Pin(i)) if i < pins => match grid_step(i, pins, cols, go) {
                Some(to) => Some(Hit::Pin(to)),
                None if matches!(go, Go::Up | Go::Back) => None, // up into the search box
                None if apps > 0 => Some(Hit::App(0)),
                None => Some(Hit::Pin(i)),
            },
            Some(Hit::App(i)) if i < apps => match go {
                Go::Up | Go::Back if i == 0 && pins > 0 => Some(Hit::Pin(pins - 1)),
                Go::Up | Go::Back if i == 0 => None,
                Go::Up | Go::Back => Some(Hit::App(i - 1)),
                Go::Down | Go::Next => Some(Hit::App((i + 1).min(apps - 1))),
                Go::PageUp => Some(Hit::App(step(i, -page, apps, false))),
                Go::PageDown => Some(Hit::App(step(i, page, apps, false))),
                Go::Home => Some(Hit::App(0)),
                Go::End => Some(Hit::App(apps - 1)),
                Go::Left | Go::Right => Some(Hit::App(i)),
            },
            _ if pins + apps == 0 || matches!(go, Go::Up | Go::Back) => None,
            _ if go == Go::PageDown && apps > 0 => Some(Hit::App(0)),
            _ => Some(first),
        };
        self.show_focus();
    }

    /// How many things used last are on the screen.
    fn recent_shown(&self) -> usize {
        let shown = |(_, h): &&(RectF, Hit)| matches!(h, Hit::Recent(_));
        self.rects.items.iter().filter(shown).count()
    }

    /// The first app in view.
    fn first_app_shown(&self) -> usize {
        let whole = |r: &RectF| r.h >= row_h() - 1.0;
        let app = |(r, h): &(RectF, Hit)| match h {
            Hit::App(i) if whole(r) => Some(*i),
            _ => None,
        };
        self.rects.items.iter().find_map(app).unwrap_or(0)
    }

    /// Scrolls what the arrow keys are on into view.
    fn show_focus(&mut self) {
        let into = |first: usize, fit: usize, row: usize| {
            first.max((row + 1).saturating_sub(fit)).min(row)
        };
        match self.focus {
            Some(Hit::Pin(i)) => {
                self.pin_row = into(self.pin_row, self.grid_rows(), i / self.cols());
            }
            Some(Hit::FolderItem(j)) => {
                let n = self.folder.and_then(|f| self.pins.start.get(f));
                let (cols, _, fit) = self.folder_grid(n.map_or(0, |f| f.items.len()));
                self.folder_row = into(self.folder_row, fit, j / cols);
            }
            Some(Hit::App(i)) => {
                let (mut top, mut heading) = (0.0, false);
                for (_, app) in self.list_rows() {
                    if app == Some(i) {
                        break;
                    }
                    heading = app.is_none();
                    top += if heading { letter_h() } else { row_h() };
                }
                let end = top + row_h();
                // Its letter comes along.
                let top = if heading { top - letter_h() } else { top };
                self.coast.stop();
                self.scroll = self.scroll.max(end - self.rects.list.h).min(top);
                self.clamp_scroll();
            }
            _ => {}
        }
    }

    /// What is under (x, y), with its line if it is a result.
    fn target(&self, x: f32, y: f32) -> Option<(Hit, Option<Line>)> {
        let hit = self.hit(x, y)?;
        let line = match hit {
            Hit::Result(i) => self.results.get(i).cloned(),
            _ => None,
        };
        Some((hit, line))
    }

    /// The button went up at (x, y): what to open. Only what it went down on.
    fn clicked(&mut self, x: f32, y: f32) -> Option<Hit> {
        let (down, line) = self.down.take()?;
        let (up, now) = self.target(x, y)?;
        let same = match (&line, &now) {
            (Some(a), Some(b)) => a.same(b),
            _ => down == up,
        };
        same.then_some(up)
    }

    /// Rows of the pinned grid.
    fn grid_rows(&self) -> usize {
        let has = |s: &str| self.opts.sections.iter().any(|x| x == s);
        if !has("pinned") {
            return 0;
        }
        let most = match has("all_apps") {
            _ if self.wide => self.wide_rows.max(1),
            true => 3,
            false => 6,
        };
        self.pins.start.len().div_ceil(self.cols()).clamp(1, most)
    }

    /// Scrolls the selected search result into view.
    fn show_selected(&mut self) {
        let last = self.selected + 1;
        self.first_result = self
            .first_result
            .max(last.saturating_sub(self.results_fit))
            .min(self.selected);
    }

    /// The columns of an open folder with `items` shortcuts, its rows, and
    /// how many of those fit.
    fn folder_grid(&self, items: usize) -> (usize, usize, usize) {
        let cols = COLS.min(items.max(1)).max(3);
        let rows = items.div_ceil(cols).max(1);
        let room = self.size_dips().1 - FOLDER_TOP - 16.0 - 80.0;
        let fit = (room / tile_h()).max(1.0) as usize;
        (cols, rows, rows.min(fit))
    }

    /// Scrolls what is under (x, y) by `steps` turns of the wheel.
    fn wheel(&mut self, x: f32, y: f32, delta: i32) {
        let steps = -delta as f32 / 120.0;
        // Positions in whole rows; `render` ends them.
        let part = &mut self.wheel_part;
        let mut by =
            |at: usize, rows: f32| at.saturating_add_signed(crate::util::whole_steps(part, rows));
        if self.folder.is_some() {
            self.folder_row = by(self.folder_row, steps);
        } else if !self.query.trim().is_empty() {
            self.first_result = by(self.first_result, steps * 3.0);
        } else if self.rects.grid.contains(x, y) {
            self.pin_row = by(self.pin_row, steps);
        } else {
            let by = self.coast.turn(self.hwnd, delta, steps * row_h() * 3.0);
            self.scroll_list(by);
        }
    }

    fn scroll_list(&mut self, by: f32) {
        let to = self.scroll + by;
        self.scroll = to;
        self.clamp_scroll();
        if self.scroll != to {
            self.coast.stop(); // at the end
        }
    }

    fn list_rows(&self) -> Vec<(char, Option<usize>)> {
        // (letter, None) is a heading; (letter, Some(i)) an app row.
        let mut rows = Vec::new();
        let mut last = None;
        for (i, a) in self.apps.iter().enumerate() {
            let l = letter_of(&a.name);
            if last != Some(l) {
                rows.push((l, None));
                last = Some(l);
            }
            rows.push((l, Some(i)));
        }
        rows
    }

    fn clamp_scroll(&mut self) {
        let max = (self.content_h - self.rects.list.h).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max);
    }

    /// Scrolls All apps so `letter` is at the top.
    fn jump_to(&mut self, letter: char) {
        let mut y = 0.0;
        for (l, app) in self.list_rows() {
            if app.is_none() && l >= letter {
                break;
            }
            y += if app.is_some() { row_h() } else { letter_h() };
        }
        self.coast.stop();
        self.scroll = y;
        self.clamp_scroll();
        self.jump = false;
    }

    /// The pin slot under a point in the grid.
    fn slot_at(&self, x: f32, y: f32) -> usize {
        let g = self.rects.grid;
        let cols = self.cols();
        let tw = g.w / cols as f32;
        let col = ((x - g.x) / tw).floor().clamp(0.0, cols as f32 - 1.0) as usize;
        let row = ((y - g.y) / tile_h()).floor().max(0.0) as usize + self.pin_row;
        (row * cols + col).min(self.pins.start.len().saturating_sub(1))
    }

    /// True when the point is in the middle part of a grid slot (where a drop
    /// makes a folder rather than moving the pin).
    fn slot_middle(&self, x: f32, y: f32) -> bool {
        let g = self.rects.grid;
        let cols = self.cols();
        let tw = g.w / cols as f32;
        let th = tile_h();
        if tw <= 0.0 || x < g.x || y < g.y {
            return false;
        }
        let fx = ((x - g.x) / tw).fract();
        let fy = ((y - g.y) / th).fract();
        (0.25..=0.75).contains(&fx) && (0.15..=0.7).contains(&fy)
    }

    /// Drops pin `from` onto pin `onto`: into it if it is a folder, else both
    /// become a new folder where `onto` was.
    fn merge_pins(&mut self, from: usize, onto: usize) {
        let n = self.pins.start.len();
        if from >= n || onto >= n || from == onto {
            return;
        }
        let dragged = self.pins.start.remove(from);
        let t = if onto > from { onto - 1 } else { onto };
        let target = &mut self.pins.start[t];
        // Folders don't nest (a folder inside one couldn't be opened): a dragged
        // folder brings its shortcuts instead.
        let (name, moved) = if dragged.group {
            (dragged.name.clone(), dragged.items)
        } else {
            ("Folder".to_string(), vec![dragged])
        };
        if target.group {
            target.items.extend(moved);
        } else {
            let first = std::mem::take(target);
            let mut items = vec![first];
            items.extend(moved);
            *target = Pin {
                name,
                target: String::new(),
                group: true,
                items,
            };
        }
        self.pins.save_start();
        self.rebuild_results();
    }

    /// Takes shortcut `item` out of the open folder, right after the folder.
    /// A folder left with one shortcut turns back into that shortcut.
    fn take_out_of_folder(&mut self, item: usize) {
        let Some(f) = self.folder else { return };
        let Some(folder) = self.pins.start.get_mut(f) else {
            return;
        };
        if item >= folder.items.len() {
            return;
        }
        let pin = folder.items.remove(item);
        let left = folder.items.len();
        self.pins.start.insert(f + 1, pin);
        if left <= 1 {
            let rest = std::mem::take(&mut self.pins.start[f].items);
            self.pins.start.remove(f);
            for (k, p) in rest.into_iter().enumerate() {
                self.pins.start.insert(f + k, p);
            }
            self.folder = None;
        }
        self.pins.save_start();
        self.rebuild_results();
    }

    /// Replaces folder `f` with its shortcuts.
    fn ungroup(&mut self, f: usize) {
        if self.pins.start.get(f).is_some_and(|p| p.group) {
            let g = self.pins.start.remove(f);
            for (k, p) in g.items.into_iter().enumerate() {
                self.pins.start.insert(f + k, p);
            }
            self.folder = None;
            self.pins.save_start();
            self.rebuild_results();
        }
    }

    /// What was used last, as much as fits in `area`, under a heading.
    fn draw_recent(
        &self,
        p: &Painter,
        area: RectF,
        state: &impl Fn(Hit, RectF),
        rects: &mut Rects,
    ) {
        let theme = self.theme;
        let rows = ((area.h - HEADER_H) / recent_h()).max(0.0) as usize;
        let rows = rows.min(RECENT_MOST);
        if self.recent.is_empty() || rows == 0 {
            return;
        }
        let head = RectF::new(area.x + 8.0, area.y, 200.0, HEADER_H);
        p.text("Recent", head, 13.0, 600, false, theme.text);
        let cw = area.w / RECENT_COLS as f32;
        let scale = crate::render::text_scale().max(1.0);
        for (i, it) in self.recent.iter().enumerate().take(rows * RECENT_COLS) {
            let r = RectF::new(
                area.x + (i % RECENT_COLS) as f32 * cw + 2.0,
                area.y + HEADER_H + (i / RECENT_COLS) as f32 * recent_h() + 1.0,
                cw - 4.0,
                recent_h() - 2.0,
            );
            state(Hit::Recent(i), r);
            rects.items.push((r, Hit::Recent(i)));
            let ir = RectF::new(r.x + 8.0, r.y + (r.h - 24.0) / 2.0, 24.0, 24.0);
            let (bmp, glyph) = match &it.what {
                RecentKind::App(a) => (
                    crate::icons::for_target(&a.target, true, p.px(ir.w)),
                    '\u{E8A5}',
                ),
                RecentKind::Found(f) => (
                    match f {
                        crate::find::Found::File { path, .. } => {
                            crate::icons::for_target(path, true, p.px(ir.w))
                        }
                        _ => None,
                    },
                    f.glyph(),
                ),
            };
            match bmp {
                Some(b) => p.bitmap(&b, ir, 1.0),
                None => p.glyph(glyph, ir, 17.0, theme.text),
            }
            let x = ir.x + ir.w + 12.0;
            let tw = r.x + r.w - 8.0 - x;
            let (big, small) = (19.0 * scale, 16.0 * scale);
            let y = r.y + (r.h - big - small) / 2.0;
            let name = RectF::new(x, y, tw, big);
            p.text(&it.title, name, 13.0, 400, false, theme.text);
            let what = RectF::new(x, y + big, tw, small);
            p.text(&it.detail, what, 11.5, 400, false, theme.text_dim);
        }
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.rects
            .items
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, h)| *h)
    }

    fn render(&mut self) -> bool {
        if let Err(e) = Surface::fit(&mut self.surface, self.hwnd, self.size_px) {
            tracing::error!("start surface failed: {e}");
            if self.surface.is_none() {
                return true;
            }
        }
        let playing = self.settle();
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let mut drawn = Drawn::default();
        let ok = surface.draw(self.dpi as f32, |p| drawn = self.draw(p, &playing));
        self.take_drawn(drawn);
        ok
    }

    /// Notes where everything was drawn.
    fn take_drawn(&mut self, drawn: Drawn) {
        self.folder_rect = drawn.folder;
        if self.query.trim().is_empty() && !self.jump {
            self.content_h = drawn.content_h;
        }
        self.rects = drawn.rects;
        self.bar = drawn.bar;
    }

    /// Works out how much fits of everything, before drawing. Returns the
    /// players to show.
    fn settle(&mut self) -> Vec<crate::media::NowPlaying> {
        let (_, h) = self.size_dips();
        let mut playing = if self.opts.show_media {
            self.media.list()
        } else {
            Vec::new()
        };
        // The players sit above the footer; the pinned grid goes first where
        // there isn't room for both.
        let recent_h = match self.recent.len().div_ceil(RECENT_COLS).min(RECENT_LEAST) {
            0 => 0.0,
            rows => HEADER_H + rows as f32 * recent_h(),
        };
        let pin_rows = self.pins.start.len().div_ceil(self.cols()).max(1);
        // Beside All apps there is room for more rows of pins.
        self.wide_rows = pin_rows.min(2);
        let grid_bottom = BODY_TOP + HEADER_H + self.grid_rows() as f32 * tile_h() + recent_h;
        let room = ((h - FOOTER_H - grid_bottom) / MEDIA_H).max(0.0) as usize;
        playing.truncate(MEDIA_MAX.min(room));
        let body_h = h - FOOTER_H - playing.len() as f32 * MEDIA_H - BODY_TOP;
        self.wide_rows = ((body_h - HEADER_H - recent_h) / tile_h()).max(1.0) as usize;
        let grid_rows = self.grid_rows();
        self.pin_row = self.pin_row.min(pin_rows.saturating_sub(grid_rows));
        let fit = (body_h / result_h()).max(1.0) as usize;
        if std::mem::replace(&mut self.results_fit, fit) != fit {
            self.show_selected();
        }
        self.first_result = self
            .first_result
            .min(self.results.len().saturating_sub(fit));
        let (_, rows, fit) = self.folder_grid(self.open_folder().map_or(0, |f| f.items.len()));
        self.folder_row = match self.open_folder() {
            Some(_) => self.folder_row.min(rows - fit),
            None => 0,
        };
        playing
    }

    /// The pin folder that is open over the menu.
    fn open_folder(&self) -> Option<&Pin> {
        self.pins.start.get(self.folder?).filter(|p| p.group)
    }

    /// Draws the menu, after `settle`.
    fn draw(&self, p: &Painter, playing: &[crate::media::NowPlaying]) -> Drawn {
        let (w, h) = self.size_dips();
        let body_top = BODY_TOP;
        let (cols, grid_rows, pin_row) = (self.cols(), self.grid_rows(), self.pin_row);
        let pin_rows = self.pins.start.len().div_ceil(cols);
        let (fit, first_result) = (self.results_fit, self.first_result);
        let theme = self.theme;
        let panel = theme.surface((0x202020, 0.86), (0xF3F3F3, 0.88));
        let panel = crate::panel::fill(panel, theme.dark);
        let field = if theme.dark {
            Rgba::hex(0xFFFFFF, 0.06)
        } else {
            Rgba::hex(0xFFFFFF, 0.8)
        };
        let footer_bg = if theme.dark {
            Rgba::hex(0x000000, 0.18)
        } else {
            Rgba::hex(0x000000, 0.04)
        };
        let list_rows = self.list_rows();
        let mut rects = Rects::default();
        let mut content_h = 0.0;
        let mut bar = self.bar;
        bar.clear();
        let hover = self.hover;
        let focus = self.focus;
        let press = self.press.as_ref().map(|p| (p.pin, p.dragging, p.to));
        let onto = self.press.as_ref().and_then(|p| p.onto);
        let folder = self.open_folder();
        let (folder_cols, folder_rows, folder_fit) =
            self.folder_grid(folder.map_or(0, |f| f.items.len()));
        let folder_row = self.folder_row;
        let folder_drag = self
            .folder_press
            .as_ref()
            .filter(|f| f.dragging)
            .map(|f| f.item);
        let mut folder_rect = None;
        {
            p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 8.0, panel);
            p.stroke_round_rect(RectF::new(0.0, 0.0, w, h), 8.0, theme.bar_border, 1.0);
            let state = |hit: Hit, r: RectF| {
                if hover == Some(hit) || focus == Some(hit) {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                if focus == Some(hit) {
                    p.stroke_round_rect(r.inset(1.0, 1.0), 5.0, theme.accent, 1.5);
                }
            };

            // Search box, or the rename field.
            let sb = RectF::new(PAD, PAD, w - 2.0 * PAD, SEARCH_H);
            p.fill_round_rect(sb, 6.0, field);
            p.fill_round_rect(
                RectF::new(sb.x + 6.0, sb.y + sb.h - 2.0, sb.w - 12.0, 2.0),
                1.0,
                theme.accent,
            );
            p.glyph(
                '\u{E721}',
                RectF::new(sb.x + 6.0, sb.y, 28.0, sb.h),
                13.0,
                theme.text_dim,
            );
            let tr = RectF::new(sb.x + 38.0, sb.y, sb.w - 52.0, sb.h);
            let hint = if self.rename.is_some() {
                "Type a new name, then press Enter"
            } else {
                "Search apps, windows, files, tabs and settings"
            };
            let field = self.field();
            if self.rename.is_some() {
                p.text(
                    "Rename:",
                    RectF::new(tr.x, tr.y, 70.0, tr.h),
                    13.0,
                    600,
                    false,
                    theme.text_dim,
                );
            }
            let tr = if self.rename.is_some() {
                RectF::new(tr.x + 70.0, tr.y, tr.w - 70.0, tr.h)
            } else {
                tr
            };
            if field.is_empty() {
                p.text(hint, tr, 14.0, 400, false, theme.text_dim);
            }
            crate::textbox::draw(
                p,
                field,
                tr,
                &crate::textbox::Style {
                    size: 14.0,
                    weight: 400,
                    text: theme.text,
                    selection: crate::textbox::selection_color(theme.accent),
                    caret: self.caret_on.then_some(theme.text),
                },
            );

            let media_h = playing.len() as f32 * MEDIA_H;
            let body_bottom = h - FOOTER_H - media_h;

            if !self.query.trim().is_empty() {
                // Search results.
                let mut y = body_top;
                if self.results.is_empty() {
                    p.text(
                        "No matches",
                        RectF::new(PAD + 12.0, y, w - 2.0 * PAD, result_h()),
                        13.0,
                        400,
                        false,
                        theme.text_dim,
                    );
                }
                for (i, line) in self.results.iter().enumerate().skip(first_result) {
                    let Line {
                        res,
                        title,
                        detail,
                        kind,
                    } = line;
                    if y + result_h() > body_bottom {
                        break;
                    }
                    let r = RectF::new(PAD, y, w - 2.0 * PAD, result_h());
                    y += result_h();
                    if i == self.selected {
                        p.fill_round_rect(r, 6.0, theme.hover);
                        p.fill_round_rect(
                            RectF::new(r.x, r.y + 12.0, 3.0, r.h - 24.0),
                            1.5,
                            theme.accent,
                        );
                    } else {
                        state(Hit::Result(i), r);
                    }
                    let ir = RectF::new(r.x + 12.0, r.y + (r.h - 22.0) / 2.0, 22.0, 22.0);
                    let bmp = match res {
                        Res::Pin(j) => self
                            .pins
                            .start
                            .get(*j)
                            .and_then(|pin| for_shortcut(&pin.target, p.px(ir.w))),
                        Res::App(j) => self
                            .apps
                            .get(*j)
                            .and_then(|a| crate::icons::for_target(&a.target, true, p.px(ir.w))),
                        Res::Window(hw) => {
                            crate::icons::for_window(util::isize_to_hwnd(*hw), p.px(ir.w))
                        }
                        Res::Command(_) => None,
                        Res::Found(j) => match self.found.get(*j) {
                            Some(crate::find::Found::File { path, .. }) => {
                                crate::icons::for_target(path, true, p.px(ir.w))
                            }
                            Some(crate::find::Found::Tab { hwnd, .. }) => {
                                crate::icons::for_window(util::isize_to_hwnd(*hwnd), p.px(ir.w))
                            }
                            _ => None,
                        },
                    };
                    match bmp {
                        Some(b) => p.bitmap(&b, ir, 1.0),
                        None => {
                            let g = match res {
                                Res::Command(Cmd::TaskManager) => '\u{E9D9}',
                                Res::Command(Cmd::BeckonSettings) => crate::gear::GLYPH,
                                Res::Command(_) => '\u{E713}',
                                Res::Pin(j) => self
                                    .pins
                                    .start
                                    .get(*j)
                                    .map_or('\u{E8A5}', |pin| shortcut_glyph(&pin.target)),
                                Res::Found(j) => {
                                    self.found.get(*j).map_or('\u{E8A5}', |f| f.glyph())
                                }
                                _ => '\u{E8A5}',
                            };
                            p.glyph(g, ir, 16.0, theme.text);
                        }
                    }
                    let tx = ir.x + ir.w + 12.0;
                    let tw = r.x + r.w - 100.0 - tx;
                    p.text(
                        title,
                        RectF::new(tx, r.y, tw, r.h),
                        13.0,
                        400,
                        false,
                        theme.text,
                    );
                    let dx = p.measure(title, 13.0, 400).ceil() + 12.0;
                    if !detail.is_empty() && tw - dx > 40.0 {
                        p.text(
                            detail,
                            RectF::new(tx + dx, r.y, tw - dx, r.h),
                            11.5,
                            400,
                            false,
                            theme.text_dim,
                        );
                    }
                    p.text(
                        kind,
                        RectF::new(r.x + r.w - 96.0, r.y, 84.0, r.h),
                        11.5,
                        400,
                        false,
                        theme.text_dim,
                    );
                    rects.items.push((r, Hit::Result(i)));
                }
                p.scroll_thumb(
                    RectF::new(w - 5.0, body_top, 3.0, body_bottom - body_top),
                    first_result as f32,
                    fit as f32,
                    self.results.len() as f32,
                    theme.text_dim.with_alpha(0.6),
                );
            } else {
                // Pinned grid.
                let show_pinned = self.shows("pinned");
                let show_apps = self.shows("all_apps");
                if show_pinned {
                    p.text(
                        "Pinned",
                        RectF::new(PAD + 8.0, body_top, 200.0, HEADER_H),
                        13.0,
                        600,
                        false,
                        theme.text,
                    );
                }
                let gy = if show_pinned {
                    body_top + HEADER_H
                } else {
                    body_top - 8.0
                };
                let full = w - 2.0 * PAD;
                let gw = if self.wide {
                    (full * WIDE_PINS).floor()
                } else {
                    full
                };
                let tw = gw / cols as f32;
                let n = if show_pinned {
                    self.pins.start.len()
                } else {
                    0
                };
                rects.grid = RectF::new(PAD, gy, gw, grid_rows as f32 * tile_h());
                if show_pinned && n == 0 {
                    p.text(
                        "Right-click an app and choose Pin to Start, or drop files on the Beckon button.",
                        RectF::new(PAD + 8.0, gy, gw - 16.0, tile_h()),
                        12.5,
                        400,
                        false,
                        theme.text_dim,
                    );
                }
                let dragging = press.filter(|(_, d, _)| *d);
                let mut order: Vec<usize> = (0..n).collect();
                if let Some((from, _, to)) = dragging {
                    let item = order.remove(from);
                    order.insert(to.min(order.len()), item);
                }
                for (slot, &i) in order
                    .iter()
                    .enumerate()
                    .skip(pin_row * cols)
                    .take(cols * grid_rows)
                {
                    let pin = &self.pins.start[i];
                    let r = RectF::new(
                        PAD + (slot % cols) as f32 * tw + 2.0,
                        gy + (slot / cols - pin_row) as f32 * tile_h() + 2.0,
                        tw - 4.0,
                        tile_h() - 4.0,
                    );
                    let lifted = dragging.is_some_and(|(from, _, _)| from == i);
                    if lifted {
                        p.fill_round_rect(r, 6.0, theme.pressed);
                    } else {
                        state(Hit::Pin(i), r);
                    }
                    if onto == Some(i) {
                        // Dropping here makes a folder (or adds to this one).
                        p.fill_round_rect(r, 6.0, theme.accent.fade(0.18));
                        p.stroke_round_rect(r.inset(0.5, 0.5), 6.0, theme.accent, 1.5);
                    }
                    let ir = RectF::new(r.x + (r.w - 32.0) / 2.0, r.y + 12.0, 32.0, 32.0);
                    if pin.group {
                        draw_folder_icon(p, ir, pin, &theme);
                    } else {
                        match for_shortcut(&pin.target, p.px(ir.w)) {
                            Some(b) => p.bitmap(&b, ir, 1.0),
                            None => p.glyph(shortcut_glyph(&pin.target), ir, 24.0, theme.text),
                        }
                    }
                    p.text(
                        &pin.name,
                        RectF::new(r.x + 4.0, r.y + 50.0, r.w - 8.0, 22.0),
                        12.0,
                        400,
                        true,
                        theme.text,
                    );
                    rects.pins.push(r);
                    rects.items.push((r, Hit::Pin(i)));
                }

                p.scroll_thumb(
                    RectF::new(
                        if self.wide { PAD + gw + 3.0 } else { w - 5.0 },
                        gy,
                        3.0,
                        rects.grid.h,
                    ),
                    pin_row as f32,
                    grid_rows as f32,
                    pin_rows as f32,
                    theme.text_dim.with_alpha(0.6),
                );

                // All apps, beside the pins or below them.
                let under = gy + grid_rows as f32 * tile_h();
                let (lx, ly) = if self.wide {
                    let x = PAD + gw + WIDE_GAP;
                    let line = RectF::new(
                        x - WIDE_GAP / 2.0 + 2.0,
                        body_top + 4.0,
                        1.0,
                        body_bottom - body_top - 12.0,
                    );
                    p.fill_round_rect(line, 0.0, theme.bar_border);
                    self.draw_recent(
                        p,
                        RectF::new(PAD, under, gw, body_bottom - under),
                        &state,
                        &mut rects,
                    );
                    (x, body_top)
                } else {
                    (PAD, under + 8.0)
                };
                if show_apps {
                    p.text(
                        "All apps",
                        RectF::new(lx + 8.0, ly, 200.0, HEADER_H),
                        13.0,
                        600,
                        false,
                        theme.text,
                    );
                }
                let list_h = if show_apps {
                    (body_bottom - 8.0 - (ly + HEADER_H)).max(0.0)
                } else {
                    0.0
                };
                let list = RectF::new(lx, ly + HEADER_H, w - PAD - lx, list_h);
                rects.list = list;
                if self.jump && show_apps {
                    // Letter grid: jump to a letter.
                    let letters: Vec<char> = "#ABCDEFGHIJKLMNOPQRSTUVWXYZ".chars().collect();
                    let present: Vec<char> = list_rows
                        .iter()
                        .filter(|(_, a)| a.is_none())
                        .map(|(l, _)| *l)
                        .collect();
                    let cols = if self.wide { 5usize } else { 7 };
                    let cw = (list.w / cols as f32).min(64.0);
                    let x0 = list.x + (list.w - cw * cols as f32) / 2.0;
                    for (i, l) in letters.iter().enumerate() {
                        let r = RectF::new(
                            x0 + (i % cols) as f32 * cw + 2.0,
                            list.y + 8.0 + (i / cols) as f32 * 44.0,
                            cw - 4.0,
                            40.0,
                        );
                        let on = present.contains(l);
                        if on {
                            state(Hit::Jump(*l), r);
                            rects.items.push((r, Hit::Jump(*l)));
                        }
                        p.text(
                            &l.to_string(),
                            r,
                            15.0,
                            600,
                            true,
                            if on {
                                theme.text
                            } else {
                                theme.text_dim.with_alpha(0.35)
                            },
                        );
                    }
                } else {
                    p.push_clip(list);
                    let mut y = list.y - self.scroll;
                    for (l, app) in &list_rows {
                        let rh = if app.is_some() { row_h() } else { letter_h() };
                        let r = RectF::new(list.x, y, list.w, rh);
                        y += rh;
                        if r.y + r.h < list.y || r.y > list.y + list.h {
                            continue;
                        }
                        let visible = RectF::new(
                            r.x,
                            r.y.max(list.y),
                            r.w,
                            (r.y + r.h).min(list.y + list.h) - r.y.max(list.y),
                        );
                        match app {
                            None => {
                                let lr = RectF::new(r.x + 4.0, r.y + 3.0, 28.0, rh - 6.0);
                                state(Hit::Letter, lr);
                                p.text(&l.to_string(), lr, 13.0, 600, true, theme.accent);
                                rects.items.push((
                                    RectF::new(lr.x, visible.y, lr.w, visible.h),
                                    Hit::Letter,
                                ));
                            }
                            Some(i) => {
                                let a = &self.apps[*i];
                                state(Hit::App(*i), r);
                                let ir =
                                    RectF::new(r.x + 10.0, r.y + (rh - 22.0) / 2.0, 22.0, 22.0);
                                match crate::icons::for_target(&a.target, true, p.px(ir.w)) {
                                    Some(b) => p.bitmap(&b, ir, 1.0),
                                    None => {
                                        p.fill_round_rect(ir, 4.0, theme.text_dim.with_alpha(0.3))
                                    }
                                }
                                p.text(
                                    &a.name,
                                    RectF::new(ir.x + 34.0, r.y, r.w - 60.0, rh),
                                    13.0,
                                    400,
                                    false,
                                    theme.text,
                                );
                                rects.items.push((visible, Hit::App(*i)));
                            }
                        }
                    }
                    content_h = y + self.scroll - list.y;
                    p.pop_clip();
                    bar.set(
                        RectF::new(w - 14.0, list.y, 14.0, list.h),
                        self.scroll,
                        list.h,
                        content_h,
                    );
                    bar.draw(p, &theme);
                    if self.apps.is_empty() && show_apps {
                        p.text(
                            "Loading apps…",
                            RectF::new(list.x + 10.0, list.y, list.w, row_h()),
                            13.0,
                            400,
                            false,
                            theme.text_dim,
                        );
                    }
                }
            }

            // Now playing, above the footer.
            for (i, np) in playing.iter().enumerate() {
                let top = h - FOOTER_H - media_h + i as f32 * MEDIA_H;
                let mr = RectF::new(PAD, top + 4.0, w - 2.0 * PAD, MEDIA_H - 10.0);
                let btn = 36.0;
                let controls_w = 3.0 * btn + 8.0;
                let info = RectF::new(mr.x, mr.y, mr.w - controls_w, mr.h);
                state(Hit::MediaApp(np.id), info);
                rects.items.push((info, Hit::MediaApp(np.id)));
                let art = RectF::new(mr.x + 6.0, mr.y + 5.0, mr.h - 10.0, mr.h - 10.0);
                crate::media::draw_art(p, art, np.art_version, &theme);
                let tx = art.x + art.w + 12.0;
                let tw = info.x + info.w - tx - 4.0;
                p.text(
                    &np.title,
                    RectF::new(tx, mr.y + 4.0, tw, 20.0),
                    13.0,
                    600,
                    false,
                    theme.text,
                );
                p.text(
                    &np.artist,
                    RectF::new(tx, mr.y + 23.0, tw, 18.0),
                    11.5,
                    400,
                    false,
                    theme.text_dim,
                );
                let mut bx = mr.x + mr.w - controls_w + 8.0;
                let by = mr.y + (mr.h - btn) / 2.0;
                for (cmd, g) in [
                    (crate::media::Cmd::Previous, '\u{E892}'),
                    (
                        crate::media::Cmd::PlayPause,
                        crate::media::play_glyph(np.playing),
                    ),
                    (crate::media::Cmd::Next, '\u{E893}'),
                ] {
                    let r = RectF::new(bx, by, btn, btn);
                    bx += btn;
                    state(Hit::Media(np.id, cmd), r);
                    p.glyph(g, r, 14.0, theme.text);
                    rects.items.push((r, Hit::Media(np.id, cmd)));
                }
            }

            // Footer: account, settings, power.
            let fr = RectF::new(0.0, h - FOOTER_H, w, FOOTER_H);
            p.fill_round_rect(fr, 0.0, footer_bg);
            p.fill_round_rect(RectF::new(0.0, fr.y, w, 1.0), 0.0, theme.bar_border);
            let cell = 40.0;
            let cy = fr.y + (FOOTER_H - cell) / 2.0;
            let footer_hover = match hover {
                Some(Hit::Footer(it)) => Some(it),
                _ => None,
            };
            let menu = (!self.popup.is_empty()).then_some(hover == Some(Hit::Menu));
            let labelled = crate::footer::has_label(
                &self.footer,
                footer_hover,
                &self.confirm,
                menu == Some(true),
            );
            if self.opts.show_user && !labelled {
                let ur = RectF::new(PAD - 4.0, cy, 240.0, cell);
                state(Hit::User, ur);
                let pic = RectF::new(ur.x + 6.0, ur.y + 6.0, 28.0, 28.0);
                match self
                    .user_pic
                    .as_deref()
                    .and_then(|f| crate::icons::for_target(f, false, p.px(pic.w)))
                {
                    Some(b) => p.bitmap(&b, pic, 1.0),
                    None => {
                        p.fill_circle(
                            pic.x + 14.0,
                            pic.y + 14.0,
                            14.0,
                            theme.text_dim.with_alpha(0.25),
                        );
                        p.glyph('\u{E77B}', pic, 14.0, theme.text);
                    }
                }
                p.text(
                    &self.user_name,
                    RectF::new(pic.x + 38.0, ur.y, ur.w - 50.0, ur.h),
                    13.0,
                    400,
                    false,
                    theme.text,
                );
                rects.items.push((ur, Hit::User));
            }
            let area = RectF::new(PAD, fr.y, w - 2.0 * PAD, FOOTER_H);
            let (icons, menu_rect) = crate::footer::draw(
                p,
                area,
                &self.footer,
                footer_hover,
                &self.confirm,
                &theme,
                PAD + 4.0,
                menu,
            );
            for (r, it) in icons {
                rects.items.push((r, Hit::Footer(it)));
            }
            if let Some(r) = menu_rect {
                rects.items.push((r, Hit::Menu));
            }

            // An open pin folder: a panel over the menu with its shortcuts.
            if let Some(f) = folder {
                // Everything underneath is out of reach while it is open.
                rects.items.clear();
                p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 8.0, Rgba::hex(0x000000, 0.35));
                let tw = ((w - 2.0 * PAD - 48.0) / COLS as f32).min(110.0);
                let pw = folder_cols as f32 * tw + 24.0;
                let ph = FOLDER_TOP + folder_fit as f32 * tile_h() + 16.0;
                let pr = RectF::new((w - pw) / 2.0, (h - ph) / 2.0 - 20.0, pw, ph);
                let bg = theme.raised(0x2B2B2B, 0xF3F3F3);
                p.fill_round_rect(pr, 10.0, bg);
                p.stroke_round_rect(pr, 10.0, theme.bar_border, 1.0);
                p.text(
                    &f.name,
                    RectF::new(pr.x + 16.0, pr.y + 8.0, pr.w - 32.0, 32.0),
                    14.0,
                    600,
                    false,
                    theme.text,
                );
                rects.items.push((pr, Hit::FolderPanel));
                for (j, it) in f
                    .items
                    .iter()
                    .enumerate()
                    .skip(folder_row * folder_cols)
                    .take(folder_fit * folder_cols)
                {
                    let r = RectF::new(
                        pr.x + 12.0 + (j % folder_cols) as f32 * tw + 2.0,
                        pr.y + FOLDER_TOP + (j / folder_cols - folder_row) as f32 * tile_h() + 2.0,
                        tw - 4.0,
                        tile_h() - 4.0,
                    );
                    if folder_drag == Some(j) {
                        p.fill_round_rect(r, 6.0, theme.pressed);
                    } else {
                        state(Hit::FolderItem(j), r);
                    }
                    let ir = RectF::new(r.x + (r.w - 32.0) / 2.0, r.y + 12.0, 32.0, 32.0);
                    match for_shortcut(&it.target, p.px(ir.w)) {
                        Some(b) => p.bitmap(&b, ir, 1.0),
                        None => p.glyph(shortcut_glyph(&it.target), ir, 24.0, theme.text),
                    }
                    p.text(
                        &it.name,
                        RectF::new(r.x + 4.0, r.y + 50.0, r.w - 8.0, 22.0),
                        12.0,
                        400,
                        true,
                        theme.text,
                    );
                    rects.items.push((r, Hit::FolderItem(j)));
                }
                p.scroll_thumb(
                    RectF::new(
                        pr.x + pr.w - 6.0,
                        pr.y + FOLDER_TOP,
                        3.0,
                        folder_fit as f32 * tile_h(),
                    ),
                    folder_row as f32,
                    folder_fit as f32,
                    folder_rows as f32,
                    theme.text_dim.with_alpha(0.6),
                );
                if folder_drag.is_some() {
                    p.text(
                        "Drop outside the folder to take it out",
                        RectF::new(pr.x, pr.y + pr.h + 6.0, pr.w, 20.0),
                        11.5,
                        400,
                        true,
                        theme.text_dim,
                    );
                }
                folder_rect = Some(pr);
            }
        }
        Drawn {
            rects,
            content_h,
            bar,
            folder: folder_rect,
        }
    }
}

/// A folder's icon: up to four of its shortcuts' icons in a 2x2 grid.
fn draw_folder_icon(p: &Painter, ir: RectF, pin: &Pin, theme: &Theme) {
    let bg = if theme.dark {
        Rgba::hex(0xFFFFFF, 0.10)
    } else {
        Rgba::hex(0x000000, 0.08)
    };
    let box_r = RectF::new(ir.x - 4.0, ir.y - 4.0, ir.w + 8.0, ir.h + 8.0);
    p.fill_round_rect(box_r, 8.0, bg);
    if pin.items.is_empty() {
        p.glyph('\u{E8B7}', ir, 22.0, theme.text);
        return;
    }
    let half = (ir.w - 2.0) / 2.0;
    for (k, it) in pin.items.iter().take(4).enumerate() {
        let r = RectF::new(
            ir.x + (k % 2) as f32 * (half + 2.0),
            ir.y + (k / 2) as f32 * (half + 2.0),
            half,
            half,
        );
        match for_shortcut(&it.target, p.px(r.w)) {
            Some(b) => p.bitmap(&b, r, 1.0),
            None if pins::is_url(&it.target) => {
                p.glyph(shortcut_glyph(&it.target), r, r.w * 0.8, theme.text)
            }
            None => p.fill_round_rect(r, 3.0, theme.text_dim.fade(0.4)),
        }
    }
}

fn paint() {
    let ok = with_start(|m| m.render());
    if ok == Some(false) {
        crate::render::reset_gfx();
        with_start(|m| m.surface = None);
    }
}

fn dip_point(lparam: LPARAM) -> Option<(f32, f32)> {
    with_start(|m| crate::util::lparam_dip(lparam, m.scale()))
}

fn open_beckon_settings() {
    let main = with_start(|m| m.main).unwrap_or_default();
    crate::app::open_settings(main);
}

fn run_cmd(c: Cmd) {
    match c {
        Cmd::Settings => apps::open("ms-settings:"),
        Cmd::BeckonSettings => open_beckon_settings(),
        Cmd::TaskManager => apps::open("taskmgr.exe"),
    }
    if let Some((_, name)) = COMMANDS.iter().find(|(k, _)| *k == c) {
        crate::learn::opened(name);
    }
}

/// Opens what a click or Enter picked. The menu hides first so the target gets focus.
fn activate(hit: Hit) {
    match hit {
        Hit::Pin(i) => {
            let pin = with_start(|m| m.pins.start.get(i).cloned()).flatten();
            match pin {
                Some(pin) if pin.group => {
                    with_start(|m| {
                        m.folder = Some(i);
                        // Opened with Enter, the keys go on inside.
                        m.focus = m.focus.map(|_| Hit::FolderItem(0));
                    });
                    paint();
                }
                Some(pin) => {
                    hide();
                    pins::launch(&pin);
                }
                None => {}
            }
        }
        Hit::FolderItem(j) => {
            let pin = with_start(|m| {
                m.folder
                    .and_then(|f| m.pins.start.get(f))
                    .and_then(|f| f.items.get(j).cloned())
            })
            .flatten();
            if let Some(pin) = pin {
                hide();
                pins::launch(&pin);
            }
        }
        Hit::FolderPanel => {}
        Hit::App(i) => {
            let app = with_start(|m| m.apps.get(i).cloned()).flatten();
            if let Some(a) = app {
                hide();
                apps::launch(&a);
            }
        }
        Hit::Recent(i) => {
            let it = with_start(|m| m.recent.get(i).cloned()).flatten();
            if let Some(it) = it {
                hide();
                match it.what {
                    RecentKind::App(a) => apps::launch(&a),
                    RecentKind::Found(f) => f.open(),
                }
            }
        }
        Hit::Result(i) => {
            let r = with_start(|m| {
                m.results.get(i).map(|l| match &l.res {
                    Res::Pin(j) => (Some(m.pins.start.get(*j).cloned()), None, None, None, None),
                    Res::App(j) => (None, m.apps.get(*j).cloned(), None, None, None),
                    Res::Window(h) => (None, None, Some(*h), None, None),
                    Res::Command(c) => (None, None, None, Some(*c), None),
                    Res::Found(j) => (None, None, None, None, m.found.get(*j).cloned()),
                })
            })
            .flatten();
            if let Some((pin, app, win, cmd, found)) = r {
                hide();
                if let Some(f) = found {
                    f.open();
                } else if let Some(Some(p)) = pin {
                    pins::launch(&p);
                } else if let Some(a) = app {
                    apps::launch(&a);
                } else if let Some(h) = win {
                    winlist::activate(util::isize_to_hwnd(h));
                } else if let Some(c) = cmd {
                    run_cmd(c);
                }
            }
        }
        Hit::Letter => {
            with_start(|m| m.jump = true);
            paint();
        }
        Hit::Jump(l) => {
            with_start(|m| m.jump_to(l));
            paint();
        }
        Hit::User => {
            hide();
            apps::open("ms-settings:accounts");
        }
        Hit::Media(id, c) => crate::media::command_to(id, c),
        Hit::MediaApp(id) => {
            hide();
            crate::media::open(id);
        }
        Hit::Menu => {
            if let Some(it) = popup_menu() {
                press_footer(it);
            }
        }
        Hit::Footer(it) => press_footer(it),
    }
}

/// The ☰ button's pop-up. Returns the picked item once the start menu has focus again.
fn popup_menu() -> Option<crate::footer::Item> {
    let (hwnd, theme, items, r, s) = with_start(|m| {
        let r = m.rects.items.iter().find(|(_, h)| *h == Hit::Menu)?.0;
        Some((m.hwnd, m.theme, m.popup.clone(), r, m.scale()))
    })
    .flatten()?;
    let at = crate::panel::top_center(hwnd, r, s);
    let picked = crate::footer::popup(&items, theme, at);
    // The pop-up took focus from the start menu: give it back, or close the
    // start menu too if the pop-up was dismissed by clicking another app.
    if !crate::popup::give_back(hwnd) {
        hide();
        return None;
    }
    paint();
    picked
}

/// A press on a footer icon or pop-up item: risky ones need their confirming presses.
fn press_footer(it: crate::footer::Item) {
    let press = with_start(|m| m.confirm.press(crate::footer::key(it), it.risky()));
    match press {
        Some(crate::footer::Press::Run) => {
            let main = with_start(|m| m.main).unwrap_or_default();
            hide();
            it.run(main);
        }
        Some(crate::footer::Press::Armed) => {
            paint();
            // Repaint when the confirmation lapses.
            if let Some(h) = with_start(|m| m.hwnd) {
                unsafe {
                    SetTimer(Some(h), TIMER_LAPSE, 3100, None);
                }
            }
        }
        _ => {}
    }
}

/// Context menu for a pin, an app or a search result.
fn context_menu(hwnd: HWND, hit: Hit) {
    if let Hit::FolderItem(j) = hit {
        folder_item_menu(hwnd, j);
        return;
    }
    const UNGROUP: usize = 10;
    const OPEN: usize = 1;
    const PIN: usize = 2;
    const UNPIN: usize = 3;
    const RENAME: usize = 4;
    const LEFT: usize = 5;
    const RIGHT: usize = 6;
    const LOCATION: usize = 7;
    const PIN_BAR: usize = 8;
    const UNPIN_BAR: usize = 9;
    const FORGET: usize = 11;
    let used = match hit {
        Hit::Recent(i) => with_start(|m| m.recent.get(i).map(|r| r.key.clone())).flatten(),
        _ => None,
    };
    let info = with_start(|m| {
        // With its place, if it is pinned.
        let known = |p: Pin| {
            let mut pins = m.pins.start.iter();
            let at = pins.position(|x| x.target.eq_ignore_ascii_case(&p.target));
            (p, at)
        };
        match hit {
            Hit::Pin(i) => m.pins.start.get(i).map(|p| (p.clone(), Some(i))),
            Hit::App(i) => m.apps.get(i).map(|a| known(pins::for_app(a))),
            Hit::Recent(i) => m.recent.get(i).map(|r| match &r.what {
                RecentKind::App(a) => known(pins::for_app(a)),
                RecentKind::Found(crate::find::Found::File { path, .. }) => {
                    known(pins::for_path(path))
                }
                RecentKind::Found(_) => known(Pin {
                    name: r.title.clone(),
                    target: r.key.clone(),
                    ..Default::default()
                }),
            }),
            Hit::Result(i) => match m.results.get(i).map(|l| &l.res) {
                Some(Res::Pin(j)) => m.pins.start.get(*j).map(|p| (p.clone(), Some(*j))),
                Some(Res::App(j)) => m.apps.get(*j).map(|a| known(pins::for_app(a))),
                Some(Res::Found(j)) => match m.found.get(*j) {
                    Some(crate::find::Found::File { path, .. }) => {
                        Some(known(pins::for_path(path)))
                    }
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    })
    .flatten();
    let Some((pin, pinned_at)) = info else { return };
    let count = with_start(|m| m.pins.start.len()).unwrap_or(0);
    let is_page = pin.target.to_ascii_lowercase().starts_with("ms-");
    let is_file = !is_page
        && !pin.target.to_ascii_lowercase().starts_with("shell:")
        && !pins::is_url(&pin.target);
    use crate::popup::{icons, Image, Item};
    let mut items = Vec::new();
    let open = Item::header(OPEN, &pin.name);
    items.push(if pin.group {
        open.icon(icons::FOLDER)
    } else if is_page || pins::is_url(&pin.target) {
        open.icon(icons::OPEN)
    } else {
        open.image(Image::Target(pin.target.clone()))
    });
    items.push(Item::sep());
    match pinned_at {
        Some(i) => {
            items.push(Item::new(UNPIN, "Unpin from Start").icon(icons::UNPIN));
            if matches!(hit, Hit::Pin(_)) {
                items.push(Item::new(RENAME, "Rename").icon(icons::RENAME));
                if i > 0 {
                    items.push(Item::new(LEFT, "Move left").icon(icons::LEFT));
                }
                if i + 1 < count {
                    items.push(Item::new(RIGHT, "Move right").icon(icons::RIGHT));
                }
            }
        }
        None => items.push(Item::new(PIN, "Pin to Start").icon(icons::PIN)),
    }
    if pin.group {
        items.push(Item::new(UNGROUP, "Ungroup").icon(icons::NEW_GROUP));
    } else if Pins::load().is_bar_pinned(&pin.target) {
        items.push(Item::new(UNPIN_BAR, "Unpin from the bar").icon(icons::UNPIN));
    } else {
        items.push(Item::new(PIN_BAR, "Pin to the bar").icon(icons::PIN));
    }
    if is_file && !pin.group {
        items.push(Item::new(LOCATION, "Open file location").icon(icons::FOLDER_OPEN));
    }
    if used.is_some() {
        items.push(Item::new(FORGET, "Remove from Recent").icon(icons::UNPIN));
    }
    let Some(theme) = with_start(|m| m.theme) else {
        return;
    };
    let cmd = crate::popup::show(items, theme);
    // The menu took focus from the start menu: give it back, or close the
    // start menu too if the menu was dismissed by clicking another app.
    if !crate::popup::give_back(hwnd) {
        hide();
        return;
    }
    let cmd = cmd.unwrap_or(0);
    match cmd {
        OPEN if pin.group => {
            if let Some(i) = pinned_at {
                with_start(|m| m.folder = Some(i));
                paint();
            }
        }
        OPEN => {
            hide();
            pins::launch(&pin);
        }
        FORGET => {
            crate::learn::forget_one(&used.unwrap_or_default());
            with_start(|m| m.refresh_recent());
            paint();
        }
        UNGROUP => {
            if let Some(i) = pinned_at {
                with_start(|m| m.ungroup(i));
                paint();
            }
        }
        UNPIN if pin.group => {
            if let Some(i) = pinned_at {
                with_start(|m| {
                    if m.pins.start.get(i).is_some_and(|p| p.group) {
                        m.pins.start.remove(i);
                        m.pins.save_start();
                        m.rebuild_results();
                    }
                });
                paint();
            }
        }
        PIN => {
            with_start(|m| {
                m.pins = Pins::load();
                if m.pins.add_start(pin.clone()) {
                    m.pins.save_start();
                }
                m.refresh_recent();
                m.rebuild_results();
            });
            paint();
        }
        UNPIN => {
            with_start(|m| {
                m.pins = Pins::load();
                m.pins.remove_start(&pin.target);
                m.pins.save_start();
                m.refresh_recent();
                m.rebuild_results();
            });
            paint();
        }
        RENAME => {
            if let Some(i) = pinned_at {
                with_start(|m| {
                    m.query.clear();
                    m.rename = Some((i, crate::textbox::TextField::new(&pin.name)));
                });
                paint();
            }
        }
        LEFT | RIGHT => {
            if let Some(i) = pinned_at {
                let j = if cmd == LEFT {
                    i.checked_sub(1)
                } else {
                    Some(i + 1)
                };
                with_start(|m| {
                    // The pins may have changed while the menu was open.
                    if let Some(j) = j.filter(|&j| i.max(j) < m.pins.start.len()) {
                        m.pins.start.swap(i, j);
                        m.pins.save_start();
                    }
                });
                paint();
            }
        }
        PIN_BAR | UNPIN_BAR => {
            let mut all = Pins::load();
            if cmd == PIN_BAR {
                all.add_bar(Pin {
                    group: false,
                    items: Vec::new(),
                    ..pin.clone()
                });
            } else {
                all.remove_bar(&pin.target);
            }
            all.save();
            with_start(|m| m.pins = all);
            crate::bar::reload_pins();
        }
        LOCATION => {
            hide();
            let arg = format!("/select,\"{}\"", pin.target);
            // Through the shared launch code, like every other launch.
            apps::run("explorer.exe", &arg);
        }
        _ => {}
    }
}

/// Right-click on a shortcut inside the open folder.
fn folder_item_menu(hwnd: HWND, j: usize) {
    use crate::popup::{icons, Image, Item};
    const OPEN: usize = 1;
    const OUT: usize = 2;
    const REMOVE: usize = 3;
    let Some((pin, theme)) = with_start(|m| {
        let f = m.folder?;
        Some((m.pins.start.get(f)?.items.get(j)?.clone(), m.theme))
    })
    .flatten() else {
        return;
    };
    let items = vec![
        Item::header(OPEN, &pin.name).image(Image::Target(pin.target.clone())),
        Item::sep(),
        Item::new(OUT, "Take out of the folder").icon(icons::LEFT),
        Item::new(REMOVE, "Unpin").icon(icons::UNPIN),
    ];
    let cmd = crate::popup::show(items, theme);
    if !crate::popup::give_back(hwnd) {
        hide();
        return;
    }
    match cmd {
        Some(OPEN) => activate(Hit::FolderItem(j)),
        Some(OUT) => {
            with_start(|m| m.take_out_of_folder(j));
            paint();
        }
        Some(REMOVE) => {
            with_start(|m| {
                let Some(f) = m.folder else { return };
                if let Some(g) = m.pins.start.get_mut(f) {
                    if j < g.items.len() {
                        g.items.remove(j);
                    }
                }
                m.pins.save_start();
                m.rebuild_results();
            });
            paint();
        }
        _ => {}
    }
}

/// Files dropped on the menu become pins.
fn on_drop(hdrop: HDROP) {
    let paths = util::dropped_files(hdrop);
    unsafe { DragFinish(hdrop) };
    if pins::pin_paths_to_start(&paths) > 0 {
        with_start(|m| m.pins = Pins::load());
        paint();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            let opened = with_start(|m| m.visible.then_some(m.opened_at)).flatten();
            if crate::panel::clicked_away(hwnd, wparam, opened, WM_START_REACTIVATE) {
                hide();
            }
            LRESULT(0)
        }
        crate::find::WM_BECKON_FOUND => {
            let got = with_start(|m| {
                if !m.visible || !m.late.take(wparam) {
                    return false;
                }
                // Keep the highlighted result where it went: late file
                // matches may sort above it, and Enter must still open it.
                let sel = m.selected;
                let picked = m.results.get(sel).cloned();
                m.rebuild_results();
                m.selected = picked
                    .and_then(|p| m.results.iter().position(|l| l.same(&p)))
                    .unwrap_or(sel.min(m.results.len().saturating_sub(1)));
                m.show_selected();
                true
            });
            if got == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_START_FILES => {
            let shown = with_start(|m| {
                m.refresh_recent();
                // Others are in their places now.
                m.down = None;
                m.visible
            });
            if shown == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_START_REACTIVATE => {
            if is_visible() {
                crate::panel::focus(hwnd);
            }
            LRESULT(0)
        }
        WM_DROPFILES => {
            on_drop(HDROP(wparam.0 as *mut _));
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            // Editing keys for the search box (or the rename field) first.
            let edited = with_start(|m| {
                let renaming = m.rename.is_some();
                // In an empty search box they go through the pins and apps.
                let arrows = renaming || !m.browsing();
                let changed = crate::textbox::key(m.field_mut(), vk, arrows)?;
                m.caret_on = true;
                if changed {
                    m.text_changed(renaming);
                }
                Some(())
            })
            .flatten();
            if edited.is_some() {
                paint();
                return LRESULT(0);
            }
            match vk {
                VK_ESCAPE => {
                    let close = with_start(|m| {
                        if let Some(f) = m.folder.take() {
                            m.focus = m.focus.map(|_| Hit::Pin(f));
                            false
                        } else if m.rename.take().is_some() || m.jump {
                            m.jump = false;
                            m.confirm.clear();
                            false
                        } else if !m.query.is_empty() {
                            m.query.clear();
                            m.rebuild_results();
                            false
                        } else {
                            true
                        }
                    });
                    if close == Some(true) {
                        hide();
                    } else {
                        paint();
                    }
                }
                VK_DOWN | VK_UP | VK_LEFT | VK_RIGHT | VK_TAB | VK_PRIOR | VK_NEXT | VK_HOME
                | VK_END => {
                    let go = match vk {
                        VK_DOWN => Go::Down,
                        VK_UP => Go::Up,
                        VK_LEFT => Go::Left,
                        VK_RIGHT => Go::Right,
                        VK_PRIOR => Go::PageUp,
                        VK_NEXT => Go::PageDown,
                        VK_HOME => Go::Home,
                        VK_END => Go::End,
                        _ if GetKeyState(VK_SHIFT.0 as i32) < 0 => Go::Back,
                        _ => Go::Next,
                    };
                    with_start(|m| {
                        if m.rename.is_some() {
                            return;
                        }
                        if m.browsing() {
                            m.move_focus(go);
                            return;
                        }
                        let page = m.results_fit.max(1) as isize;
                        match go {
                            Go::Down | Go::Next => m.step_result(1, true),
                            Go::Up | Go::Back => m.step_result(-1, true),
                            Go::PageDown => m.step_result(page, false),
                            Go::PageUp => m.step_result(-page, false),
                            _ => {}
                        }
                    });
                    paint();
                }
                VK_RETURN => {
                    let rename = with_start(|m| m.rename.take()).flatten();
                    if let Some((i, name)) = rename {
                        with_start(|m| {
                            let name = name.trim();
                            if let Some(p) = m.pins.start.get_mut(i) {
                                if !name.is_empty() {
                                    p.name = name.to_string();
                                    m.pins.save_start();
                                }
                            }
                        });
                        paint();
                    } else if with_start(|m| !m.results.is_empty()) == Some(true) {
                        let i = with_start(|m| m.selected).unwrap_or(0);
                        activate(Hit::Result(i));
                    } else if let Some(hit) = with_start(|m| m.focus).flatten() {
                        activate(hit);
                    }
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
            let changed = with_start(|m| {
                let renaming = m.rename.is_some();
                if !crate::textbox::char_in(m.field_mut(), ch) {
                    return false;
                }
                m.text_changed(renaming);
                true
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DRAG => {
            let _ = KillTimer(Some(hwnd), TIMER_DRAG);
            let moved = with_start(|m| {
                let p = m.press.as_mut()?;
                let (slot, since, _, _) = p.pending?;
                if !p.dragging || p.onto.is_some() || since.elapsed() < DRAG_DWELL {
                    return None;
                }
                p.to = slot;
                p.pending = None;
                Some(())
            })
            .flatten();
            if moved.is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_LAPSE => {
            let _ = KillTimer(Some(hwnd), TIMER_LAPSE);
            paint();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CARET => {
            with_start(|m| m.caret_on = !m.caret_on);
            paint();
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = with_start(|m| {
                let by = m.coast.step(hwnd)?;
                m.scroll_list(by);
                m.visible.then_some(())
            });
            if moved.flatten().is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = crate::util::wheel_delta(wparam);
            let mut pt = crate::util::lparam_point(lparam);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            with_start(|m| {
                let s = m.scale();
                m.wheel(pt.x as f32 / s, pt.y as f32 / s, delta);
            });
            paint();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some((x, y)) = dip_point(lparam) {
                let in_box = with_start(|m| {
                    if !crate::textbox::contains(m.field(), x, y) {
                        return false;
                    }
                    crate::textbox::mouse_down(m.field_mut(), x);
                    m.selecting = true;
                    m.caret_on = true;
                    true
                });
                if in_box == Some(true) {
                    SetCapture(hwnd);
                    paint();
                    return LRESULT(0);
                }
                let held = with_start(|m| {
                    if m.folder.is_some() || !m.bar.press(x, y) {
                        return false;
                    }
                    m.coast.stop();
                    m.scroll = m.bar.drag(y).unwrap_or(m.scroll);
                    m.down = None;
                    m.hover = None;
                    true
                });
                if held == Some(true) {
                    SetCapture(hwnd);
                    paint();
                    return LRESULT(0);
                }
                with_start(|m| m.down = m.target(x, y));
                with_start(|m| match m.hit(x, y) {
                    Some(Hit::Pin(i)) => {
                        m.press = Some(Press {
                            pin: i,
                            x,
                            y,
                            dragging: false,
                            to: i,
                            onto: None,
                            pending: None,
                        });
                    }
                    Some(Hit::FolderItem(j)) => {
                        m.folder_press = Some(FolderPress {
                            item: j,
                            x,
                            y,
                            dragging: false,
                        });
                    }
                    _ => {}
                });
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(lparam) {
                let changed = with_start(|m| {
                    if !m.tracking {
                        m.tracking = crate::util::track_leave(hwnd);
                    }
                    if m.selecting {
                        crate::textbox::mouse_drag(m.field_mut(), x);
                        return true;
                    }
                    if let Some(to) = m.bar.drag(y) {
                        m.scroll = to;
                        return true;
                    }
                    if let Some(f) = m.folder_press.as_mut() {
                        if !f.dragging && ((x - f.x).abs() > 6.0 || (y - f.y).abs() > 6.0) {
                            f.dragging = true;
                            return true;
                        }
                    }
                    let to = m.slot_at(x, y);
                    let middle = m.slot_middle(x, y);
                    let n = m.pins.start.len();
                    if let Some(p) = m.press.as_mut() {
                        if !p.dragging && ((x - p.x).abs() > 6.0 || (y - p.y).abs() > 6.0) {
                            p.dragging = true;
                        }
                        if p.dragging {
                            // Over the middle of a slot: make a folder with the pin
                            // shown there (the pins don't shift, so it stays put).
                            // Near a slot's edges: move into that slot.
                            let shown = |slot: usize| -> Option<usize> {
                                let mut order: Vec<usize> =
                                    (0..n).filter(|i| *i != p.pin).collect();
                                order.insert(p.to.min(order.len()), p.pin);
                                order.get(slot).copied()
                            };
                            let onto = middle.then(|| shown(to)).flatten().filter(|o| *o != p.pin);
                            let mut moved = p.onto != onto;
                            p.onto = onto;
                            if onto.is_some() || to == p.to {
                                p.pending = None;
                            } else {
                                // Shift only after resting near the edge a moment.
                                // The pointer must nearly stop there: a slow drag
                                // toward a pin's middle keeps moving and never shifts.
                                match p.pending {
                                    Some((slot, since, px, py))
                                        if slot == to
                                            && (x - px).abs() <= 3.0
                                            && (y - py).abs() <= 3.0 =>
                                    {
                                        if since.elapsed() >= DRAG_DWELL {
                                            p.to = to;
                                            p.pending = None;
                                            moved = true;
                                        }
                                    }
                                    _ => {
                                        p.pending = Some((to, std::time::Instant::now(), x, y));
                                        SetTimer(
                                            Some(hwnd),
                                            TIMER_DRAG,
                                            DRAG_DWELL.as_millis() as u32 + 10,
                                            None,
                                        );
                                    }
                                }
                            }
                            return moved;
                        }
                    }
                    let h = m.hit(x, y);
                    let bar = m.folder.is_none() && m.bar.hover(Some((x, y)));
                    std::mem::replace(&mut m.hover, h) != h || bar
                });
                if changed == Some(true) {
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_start(|m| {
                m.tracking = false;
                m.hover = None;
                m.bar.hover(None);
            });
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // Take the press before releasing capture: WM_CAPTURECHANGED (sent
            // during ReleaseCapture) would otherwise cancel the drag first.
            let press = with_start(|m| m.press.take()).flatten();
            let scrolled = with_start(|m| m.bar.release()) == Some(true);
            let _ = ReleaseCapture();
            if scrolled {
                with_start(|m| {
                    m.tracking = crate::util::track_leave_after_drag(hwnd);
                    if !m.tracking {
                        m.bar.hover(None);
                    }
                });
                paint();
                return LRESULT(0);
            }
            if with_start(|m| std::mem::take(&mut m.selecting)) == Some(true) {
                return LRESULT(0);
            }
            let Some((x, y)) = dip_point(lparam) else {
                return LRESULT(0);
            };
            let went_down = with_start(|m| m.down.as_ref().map(|(h, _)| *h)).flatten();
            let clicked = with_start(|m| m.clicked(x, y)).flatten();
            // A shortcut dragged out of the open folder leaves it.
            let fpress = with_start(|m| m.folder_press.take()).flatten();
            if let Some(f) = fpress.as_ref().filter(|f| f.dragging) {
                let outside = with_start(|m| m.folder_rect.is_some_and(|r| !r.contains(x, y)))
                    .unwrap_or(false);
                if outside {
                    with_start(|m| m.take_out_of_folder(f.item));
                }
                paint();
                return LRESULT(0);
            }
            // With a folder open, a click outside it closes the folder.
            let folder_open = with_start(|m| m.folder.is_some()).unwrap_or(false);
            if folder_open {
                if let Some(h @ Hit::FolderItem(_)) = clicked {
                    activate(h);
                } else if went_down.is_none() && with_start(|m| m.hit(x, y)).flatten().is_none() {
                    with_start(|m| {
                        m.folder = None;
                        m.focus = None;
                    });
                    paint();
                }
                return LRESULT(0);
            }
            if let Some((p, onto)) = press
                .as_ref()
                .filter(|p| p.dragging)
                .and_then(|p| p.onto.map(|o| (p, o)))
            {
                with_start(|m| m.merge_pins(p.pin, onto));
                paint();
                return LRESULT(0);
            }
            if let Some(p) = press.as_ref().filter(|p| p.dragging) {
                with_start(|m| {
                    if p.pin < m.pins.start.len() {
                        let pin = m.pins.start.remove(p.pin);
                        let to = p.to.min(m.pins.start.len());
                        m.pins.start.insert(to, pin);
                        m.pins.save_start();
                    }
                });
                paint();
                return LRESULT(0);
            }
            if let Some(hit) = clicked {
                activate(hit);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let scale = with_start(|m| m.scale()).unwrap_or(1.0);
            let on_text = |x, y| {
                with_start(|m| m.folder.is_none() && crate::textbox::contains(m.field(), x, y))
                    .unwrap_or(false)
            };
            if util::text_cursor(hwnd, lparam, scale, on_text) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            if with_start(|m| m.press.as_ref().is_some_and(|p| p.dragging)) == Some(true)
                && HWND(lparam.0 as *mut _) != hwnd
            {
                with_start(|m| m.press = None);
                paint();
            }
            if with_start(|m| m.bar.release()) == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if let Some((x, y)) = dip_point(lparam) {
                if let Some(hit) = with_start(|m| m.hit(x, y)).flatten() {
                    context_menu(hwnd, hit);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden panel's drawing buffers (see `app::schedule_trim`); the
/// next paint grows them back.
pub fn trim() {
    with_start(|m| Surface::trim(&mut m.surface, m.hwnd));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_go_through_a_grid_and_out_of_it() {
        // 8 cells in rows of 6: 0-5 and 6-7.
        let go = |at, to| grid_step(at, 8, 6, to);
        assert_eq!(go(0, Go::Right), Some(1));
        assert_eq!(go(5, Go::Right), Some(6));
        assert_eq!(go(0, Go::Left), Some(0));
        assert_eq!(go(1, Go::Down), Some(7));
        assert_eq!(go(4, Go::Down), Some(7), "the last row is shorter");
        assert_eq!(go(6, Go::Down), None);
        assert_eq!(go(7, Go::Up), Some(1));
        assert_eq!(go(3, Go::Up), None);
        assert_eq!((go(7, Go::Next), go(0, Go::Back)), (None, None));
        assert_eq!((go(3, Go::Home), go(3, Go::End)), (Some(0), Some(7)));
        assert_eq!(grid_step(0, 0, 6, Go::Down), None);
    }

    #[test]
    fn results_go_around_but_pages_stop() {
        assert_eq!(step(9, 1, 10, true), 0);
        assert_eq!(step(0, -1, 10, true), 9);
        assert_eq!(step(7, 5, 10, false), 9);
        assert_eq!(step(2, -5, 10, false), 0);
        assert_eq!(step(0, 1, 0, true), 0);
    }

    fn filled(w: i32, h: i32) -> Start {
        let none = HWND::default();
        let mut m = Start::new(none, none);
        m.theme = Theme::current(crate::config::ThemeMode::Dark, true);
        m.opts.show_media = false;
        m.user_name = "Your name".into();
        m.size_px = (w, h);
        m.wide = m.goes_wide(w as f32);
        m.footer = vec![crate::footer::Item::Lock, crate::footer::Item::Settings];
        let pin = |i: usize| Pin {
            name: format!("Pin {i}"),
            target: format!(r"C:\pin{i}.exe"),
            ..Default::default()
        };
        m.pins.start = (1..=13).map(pin).collect();
        let app = |n: &str| apps::App {
            name: n.into(),
            target: format!("{n}.app"),
            id: Default::default(),
        };
        let names = [
            "Archive tool",
            "Audio editor",
            "Backup",
            "Blender",
            "Books",
            "Calculator",
            "Calendar",
            "Camera",
            "Chess",
            "Discord",
            "Editor",
            "Files",
            "Games",
            "Music",
            "Notes",
            "Photos",
        ];
        m.apps = names.map(app).to_vec();
        let used = |what, title: &str, detail: &str| Recent {
            what,
            title: title.into(),
            detail: detail.into(),
            key: String::new(),
        };
        let file = crate::find::Found::File {
            path: r"D:\Documents\Holiday plans.docx".into(),
            name: "Holiday plans.docx".into(),
            folder: false,
        };
        let page = crate::find::setting_at("MS-settings:display").expect("a page");
        m.recent = vec![
            used(RecentKind::App(app("Music")), "Music", "App, today"),
            used(
                RecentKind::Found(file),
                "Holiday plans.docx",
                r"D:\Documents, yesterday",
            ),
            used(RecentKind::App(app("Games")), "Games", "App, yesterday"),
            used(RecentKind::Found(page), "Display", "Settings, 3 days ago"),
            used(RecentKind::App(app("Chess")), "Chess", "App, 5 days ago"),
        ];
        m
    }

    fn shown(m: &mut Start, name: &str) {
        let size = m.size_dips();
        let playing = m.settle();
        let mut drawn = Drawn::default();
        crate::render::picture::save(name, size, 0, |p| drawn = m.draw(p, &playing));
        m.take_drawn(drawn);
    }

    /// The menu, to look at.
    #[test]
    #[ignore]
    fn pictures() {
        for (name, w, h, scale) in [
            ("wide", 900, 700, 1.0),
            ("wide-large", 920, 700, 1.5),
            ("wide-low", 900, 440, 1.0),
            ("narrow", 600, 700, 1.0),
        ] {
            crate::render::set_ui(scale, 1.0, 20.0);
            let mut m = filled(w, h);
            m.focus = Some(Hit::Recent(1));
            shown(&mut m, &format!("start-{name}"));
        }
    }

    /// The arrow keys go over to All apps and back, and through what was used
    /// last.
    #[test]
    #[ignore]
    fn arrows_go_from_side_to_side() {
        crate::render::set_ui(1.0, 1.0, 20.0);
        let mut m = filled(900, 700);
        shown(&mut m, "start-keys");
        let mut go = |from: Hit, go: Go| {
            m.focus = Some(from);
            m.move_focus(go);
            m.focus
        };
        assert_eq!(go(Hit::Pin(3), Go::Right), Some(Hit::Pin(4)));
        assert_eq!(go(Hit::Pin(4), Go::Right), Some(Hit::App(0)));
        assert_eq!(go(Hit::App(2), Go::Left), Some(Hit::Pin(0)));
        assert_eq!(go(Hit::Pin(12), Go::Down), Some(Hit::Recent(0)));
        assert_eq!(go(Hit::Recent(0), Go::Right), Some(Hit::Recent(1)));
        assert_eq!(go(Hit::Recent(1), Go::Right), Some(Hit::App(0)));
        assert_eq!(go(Hit::Recent(0), Go::Up), Some(Hit::Pin(12)));
        assert_eq!(go(Hit::Recent(4), Go::Next), Some(Hit::App(0)));
        assert_eq!(go(Hit::App(0), Go::Back), Some(Hit::Recent(4)));
    }

    #[test]
    fn what_counts_as_a_document() {
        assert!(is_document(r"c:\users\me\plans.docx"));
        assert!(!is_document(r"c:\games\game.exe"));
        assert!(!is_document(r"\\server\share\plans.docx"));
        assert!(!is_document("ms-settings:display"));
        assert!(!is_document("lock"));
        assert!(!is_document(""));
    }
}
