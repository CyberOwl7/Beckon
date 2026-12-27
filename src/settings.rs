//! Beckon Settings: a window with one page per area. Every change is written to
//! config.toml right away (keeping comments and hand edits, via toml_edit), and
//! Beckon's file watcher applies it live.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::render::{Painter, RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::{monitors, util, zones};

pub const CLASS: &str = "Beckon.Settings";
const WM_MOUSELEAVE: u32 = 0x02A3;
const HOTKEY_PROBE_ID: i32 = 0xBEC;

const NAV_W: f32 = 240.0;
const PAD: f32 = 28.0;
const ROW_H: f32 = 64.0;
const ROW_SHORT_H: f32 = 48.0;
const HEADER_H: f32 = 40.0;
const CTL_H: f32 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Bar,
    Start,
    Pins,
    Menu,
    Look,
    Hotkeys,
    Zones,
    Tray,
    Notifications,
    Startup,
    Rules,
    Profiles,
    About,
}

const PAGES: [(Page, &str, char); 13] = [
    (Page::Bar, "Bar", '\u{E75B}'),
    (Page::Start, "Start menu", '\u{E8FC}'),
    (Page::Pins, "Pins", '\u{E718}'),
    (Page::Menu, "Cursor menu", '\u{E8A9}'),
    (Page::Look, "Menus and sizes", '\u{E771}'),
    (Page::Hotkeys, "Hotkeys", '\u{E765}'),
    (Page::Zones, "Zones", '\u{E80A}'),
    (Page::Tray, "Tray", '\u{E9E9}'),
    (Page::Notifications, "Notifications", '\u{E7E7}'),
    (Page::Startup, "Startup apps", '\u{E7E8}'),
    (Page::Rules, "App rules", '\u{E767}'),
    (Page::Profiles, "Profiles", '\u{E77B}'),
    (Page::About, "General and about", '\u{E946}'),
];

/// What a row shows on its right side.
#[derive(Debug, Clone)]
enum Ctl {
    Header,
    Note,
    Toggle(bool),
    /// Options as (value, label) and the current value.
    Choice(Vec<(String, String)>, String),
    Number {
        value: i64,
        unit: &'static str,
    },
    Hotkey(String),
    Buttons(Vec<String>),
    /// A zone layout preview with previous/next/edit buttons.
    Zones(Vec<crate::layout::Frac>),
    /// A text field being edited (renaming a pin).
    Edit(String),
}

/// What a row changes.
#[derive(Debug, Clone, PartialEq)]
enum Act {
    None,
    /// A config value at this path.
    Set(Vec<String>),
    /// Like Set, but the first option removes the key ("same as default").
    SetOrRemove(Vec<String>),
    Number(Vec<String>, i64, i64, i64),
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
    /// Add a program to the Startup apps page, the same way.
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
    /// Which monitor the per-monitor rows on the Bar page edit.
    PickMonitor,
    /// A monitor's own wallpaper (by Windows' name of it): Choose / Reset.
    Picture(String),
    /// A monitor's bar style: first option follows the main setting.
    MonitorMode(usize),
    /// A per-monitor switch: Default (remove) / Show (true) / Hide (false).
    BoolOrRemove(Vec<String>),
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
    Shell,
    ShellAtSignIn,
}

#[derive(Debug, Clone)]
struct Row {
    title: String,
    desc: String,
    ctl: Ctl,
    act: Act,
}

/// Extra words a setting can be found by (its config key and common names).
fn keywords(r: &Row) -> String {
    let mut k = match &r.act {
        Act::Set(p) | Act::SetOrRemove(p) | Act::BoolOrRemove(p) | Act::Number(p, ..) => {
            p.join(" ").replace('_', " ")
        }
        Act::PickMonitor | Act::MonitorMode(_) => "per monitor display screen layout".into(),
        Act::Hotkey(k) => format!("{k} shortcut keyboard"),
        Act::Picture(_) => "background picture desktop image per monitor".into(),
        _ => String::new(),
    };
    let t = r.title.to_lowercase();
    for (has, extra) in [
        ("hide", "autohide auto-hide"),
        ("height", "size tall"),
        ("icon", "size big small scale"),
        ("width", "size wide ultrawide"),
        ("theme", "dark light mode color colour"),
        ("blur", "acrylic transparency translucent"),
        ("hotkey", "shortcut keyboard"),
        ("preview", "thumbnail"),
        ("clock", "time date"),
        ("tray", "notification area system icons"),
        ("pin", "pinned shortcut"),
        ("monitor", "display screen"),
        ("full-screen", "fullscreen game gaming"),
        (
            "quiet",
            "efficiency mode ecoqos priority background game gaming performance",
        ),
        ("volume", "sound audio"),
        (
            "report a problem",
            "debug diagnostics bug log troubleshoot support crash",
        ),
        (
            "sign-in",
            "startup autostart boot login log-in tray minimize",
        ),
        ("accent", "theme color colour wallpaper highlight"),
        ("wallpaper", "background picture desktop image"),
        ("desktop icons", "files shortcuts folders recycle bin"),
        ("animation", "motion smooth slide fade effects speed reduce"),
        ("colour", "color hex accent theme"),
        (
            "translucen",
            "transparency transparent blur acrylic glass theme",
        ),
    ] {
        if t.contains(has) {
            k.push(' ');
            k.push_str(extra);
        }
    }
    k
}

fn row(title: &str, desc: &str, ctl: Ctl, act: Act) -> Row {
    Row {
        title: title.into(),
        desc: desc.into(),
        ctl,
        act,
    }
}

fn header(title: &str) -> Row {
    row(title, "", Ctl::Header, Act::None)
}

fn path(p: &[&str]) -> Vec<String> {
    p.iter().map(|s| s.to_string()).collect()
}

fn opts(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(v, l)| (v.to_string(), l.to_string()))
        .collect()
}

fn toggle(title: &str, desc: &str, on: bool, p: &[&str]) -> Row {
    row(title, desc, Ctl::Toggle(on), Act::Set(path(p)))
}

fn choice(title: &str, desc: &str, o: &[(&str, &str)], cur: &str, p: &[&str]) -> Row {
    row(
        title,
        desc,
        Ctl::Choice(opts(o), cur.to_string()),
        Act::Set(path(p)),
    )
}

#[allow(clippy::too_many_arguments)]
fn number(
    title: &str,
    desc: &str,
    v: i64,
    unit: &'static str,
    p: &[&str],
    min: i64,
    max: i64,
    step: i64,
) -> Row {
    row(
        title,
        desc,
        Ctl::Number { value: v, unit },
        Act::Number(path(p), min, max, step),
    )
}

/// serde's lowercase name of an enum value ("centered", "bottom", ...).
fn name_of<T: serde::Serialize>(v: &T) -> String {
    toml::Value::try_from(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
enum EditTarget {
    Start(usize),
    Bar(usize),
    /// By name: the list is sorted, so a rename moves profiles.
    Profile(String),
    WeatherCity,
    CustomColor,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Nav(usize),
    /// The "Show bar" switch at the bottom of the sidebar.
    ShowBar,
    /// The search box at the top of the sidebar.
    Search,
    /// Row index and the part of its control (segment, button, -1/+1...).
    Ctl(usize, i32),
}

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
    /// The monitor whose layout the Bar page shows (its number).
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
        set_dark_title(hwnd, theme.dark);
        paint();
    }
}

/// Makes the window's title bar dark or light.
fn set_dark_title(hwnd: HWND, dark: bool) {
    let dark = windows::core::BOOL::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            std::mem::size_of::<windows::core::BOOL>() as u32,
        );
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

/// True while Settings is open with its "Show bar" switch on: the bars stay
/// visible so changes to their look can be seen as they are made.
pub fn keeps_bar() -> bool {
    SHOW_BAR.with(|c| c.get()) && with_settings(|_| ()).is_some()
}

fn with_settings<R>(f: impl FnOnce(&mut Settings) -> R) -> Option<R> {
    SETTINGS.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Closes the settings window, if it is open.
pub fn close() {
    if let Some(h) = with_settings(|s| s.hwnd) {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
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

/// Opens settings on the Pins page.
/// Opens Settings on the App rules page (from the mixer).
pub fn open_rules() {
    let main = crate::app::main_hwnd();
    open(main);
    with_settings(|s| s.set_page(Page::Rules));
    paint();
}

pub fn open_pins(main: HWND) {
    open(main);
    with_settings(|s| s.set_page(Page::Pins));
    paint();
}

pub fn open_startup() {
    open(crate::app::main_hwnd());
    with_settings(|s| s.set_page(Page::Startup));
    paint();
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
/// Start): the Pins page lists pins by position, so it is drawn again.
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
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let dpi = monitors::all()
            .into_iter()
            .find(|m| m.handle == mon)
            .map_or(96, |m| m.dpi);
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
        set_dark_title(hwnd, theme.dark);
        set_icon(hwnd, theme.accent);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        Ok(Settings {
            hwnd,
            main,
            surface: None,
            dpi: GetDpiForWindow(hwnd).max(96),
            theme,
            cfg,
            page: Page::Bar,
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
            bar_monitor: 1,
            search: crate::textbox::TextField::new(""),
            search_focus: false,
            recorded_key: false,
            flash: Vec::new(),
            selecting: false,
            size_px: (rc.right - rc.left, rc.bottom - rc.top),
        })
    }
}

// ---------- Writing config.toml ----------

/// Sets (or with None removes) the value at `path` in config.toml, keeping
/// everything else in the file as it is.
fn write_value(path: &[String], value: Option<toml_edit::Value>) {
    write_values(vec![(path.to_vec(), value)]);
}

/// Sets (or, with None, removes) several settings in config.toml in one
/// save: one write, so one reload, and never half of a pair on disk.
fn write_values(changes: Vec<(Vec<String>, Option<toml_edit::Value>)>) {
    crate::config::edit_file(|doc| {
        for (path, value) in changes {
            let Some((last, parents)) = path.split_last() else {
                return false;
            };
            let mut item = doc.as_item_mut();
            for seg in parents {
                if item.get(seg).is_none() {
                    if let Some(t) = item.as_table_like_mut() {
                        let mut table = toml_edit::Table::new();
                        table.set_implicit(true);
                        t.insert(seg, toml_edit::Item::Table(table));
                    }
                }
                item = &mut item[seg.as_str()];
            }
            let Some(table) = item.as_table_like_mut() else {
                tracing::error!(?path, "config path is not a table");
                return false;
            };
            match value {
                Some(mut v) => {
                    if let Some(old) = table.get(last).and_then(|i| i.as_value()) {
                        *v.decor_mut() = old.decor().clone();
                    }
                    table.insert(last, toml_edit::Item::Value(v));
                }
                None => {
                    table.remove(last);
                }
            }
        }
        true
    });
}

/// One row per known entry of an ordered list setting: shown entries first,
/// in order, with Up/Down/Hide, then the hidden ones with Show.
fn list_rows(r: &mut Vec<Row>, p: &[&str], known: &[(&str, &str)], cur: &[String]) {
    let label = |v: &str| {
        known
            .iter()
            .find(|(k, _)| *k == v)
            .map(|(_, l)| l.to_string())
    };
    for v in cur {
        if let Some(l) = label(v) {
            r.push(row(
                &l,
                "",
                Ctl::Buttons(vec!["Up".into(), "Down".into(), "Hide".into()]),
                Act::ListItem(path(p), v.clone(), true),
            ));
        }
    }
    for (k, l) in known {
        if !cur.iter().any(|c| c == k) {
            r.push(row(
                l,
                "Hidden",
                Ctl::Buttons(vec!["Show".into()]),
                Act::ListItem(path(p), k.to_string(), false),
            ));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FooterPlace {
    Row,
    Popup,
    Hidden,
}

/// The bottom row and the ☰ pop-up: every item can go in either, both or neither.
/// Shown on both the Cursor menu and Start menu pages, since both menus use it.
fn footer_rows(r: &mut Vec<Row>, footer: &crate::config::Footer) {
    let (row_items, popup) = crate::footer::lists(footer);
    let (row_items, popup) = (&row_items, &popup);
    let label = |v: &str| crate::footer::Item::from_name(v).map(|it| it.label());
    let both = |v: &str| row_items.iter().any(|x| x == v) && popup.iter().any(|x| x == v);
    // Beckon settings can't be hidden from both: it is the way back here.
    let keep = |v: &str| v == crate::footer::KEEP && !both(v);
    let buttons = |v: &str, to: &str| {
        let mut b = vec!["Up".to_string(), "Down".to_string(), to.to_string()];
        if !keep(v) {
            b.push("Hide".into());
        }
        Ctl::Buttons(b)
    };
    let desc = |v: &str, also: &'static str| {
        if both(v) {
            also
        } else if keep(v) {
            "Always shown somewhere, so Settings stays reachable"
        } else {
            ""
        }
    };
    r.push(header("Bottom row of the menus"));
    for v in row_items {
        if let Some(l) = label(v) {
            r.push(row(
                l,
                desc(v, "Also in the ☰ menu"),
                buttons(v, "To menu"),
                Act::Footer(v.clone(), FooterPlace::Row),
            ));
        }
    }
    r.push(header("☰ menu beside the bottom row"));
    for v in popup {
        if let Some(l) = label(v) {
            r.push(row(
                l,
                desc(v, "Also on the bottom row"),
                buttons(v, "To row"),
                Act::Footer(v.clone(), FooterPlace::Popup),
            ));
        }
    }
    let hidden: Vec<_> = crate::footer::ALL
        .iter()
        .filter(|(_, n)| !row_items.iter().any(|x| x == n) && !popup.iter().any(|x| x == n))
        .collect();
    if !hidden.is_empty() {
        r.push(header("Not shown"));
        for (it, n) in hidden {
            r.push(row(
                it.label(),
                "",
                Ctl::Buttons(vec!["Add to row".into(), "Add to menu".into()]),
                Act::Footer(n.to_string(), FooterPlace::Hidden),
            ));
        }
    }
}

/// Moves a footer item for a press on button `part` of its row.
fn footer_move(cfg: &Config, v: &str, place: FooterPlace, part: i32) {
    let (mut row_items, mut popup) = crate::footer::lists(&cfg.footer);
    let (list, other) = match place {
        FooterPlace::Row => (&mut row_items, &mut popup),
        FooterPlace::Popup => (&mut popup, &mut row_items),
        FooterPlace::Hidden => {
            match part {
                0 => row_items.push(v.to_string()),
                1 => popup.push(v.to_string()),
                _ => return,
            }
            save_footer(&row_items, &popup);
            return;
        }
    };
    let Some(i) = list.iter().position(|x| x == v) else {
        return;
    };
    match part {
        0 if i > 0 => list.swap(i, i - 1),
        1 if i + 1 < list.len() => list.swap(i, i + 1),
        2 => {
            list.remove(i);
            if !other.iter().any(|x| x == v) {
                other.push(v.to_string());
            }
        }
        // Hide, unless that would leave Beckon settings nowhere.
        3 if v != crate::footer::KEEP || other.iter().any(|x| x == v) => {
            list.remove(i);
        }
        _ => return,
    }
    save_footer(&row_items, &popup);
}

fn save_footer(row_items: &[String], popup: &[String]) {
    write_values(vec![
        (path(&["footer", "items"]), Some(str_array(row_items))),
        (path(&["footer", "popup"]), Some(str_array(popup))),
    ]);
}

/// The current value of a list setting, read from the config file's model.
fn list_value(cfg: &Config, p: &[String]) -> Vec<String> {
    let v = toml::Value::try_from(cfg).ok();
    let mut cur = v.as_ref();
    for seg in p {
        cur = cur.and_then(|c| c.get(seg));
    }
    cur.and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Saves which tray programs stay on the bar and which stay behind ^.
pub(crate) fn save_tray_lists(pinned: &[String], hidden: &[String]) {
    write_values(vec![
        (path(&["tray", "pinned"]), Some(str_array(pinned))),
        (path(&["tray", "hidden"]), Some(str_array(hidden))),
    ]);
}

/// Adds `exe` to (or takes it off) the "quiet while gaming" list.
pub fn set_quiet_app(exe: &str, on: bool) {
    let cfg = Config::load().unwrap_or_default();
    let k = crate::quiet::key(exe);
    let mut list = cfg.general.quiet_apps;
    let had = list.iter().any(|a| crate::quiet::key(a) == k);
    if on == had {
        return;
    }
    if on {
        list.push(k);
    } else {
        list.retain(|a| crate::quiet::key(a) != k);
    }
    write_value(&path(&["general", "quiet_apps"]), Some(str_array(&list)));
}

/// A menu of running apps (windows and tray icons) that aren't `listed` yet.
fn pick_running_app(cfg: &Config, listed: &[String]) -> Option<String> {
    let listed: Vec<String> = listed.iter().map(|a| crate::quiet::key(a)).collect();
    let (shown, hidden) = crate::tray::icons();
    let mut names: Vec<String> = crate::winlist::windows()
        .into_iter()
        .map(|w| crate::quiet::key(&w.exe))
        .chain(
            shown
                .iter()
                .chain(hidden.iter())
                .map(|t| crate::quiet::key(&t.exe)),
        )
        .filter(|k| crate::quiet::allowed(k) && !listed.contains(k))
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        crate::install::show_message(
            "Every running app is already on the list. Use Browse… to add another program.",
        );
        return None;
    }
    let items = names
        .iter()
        .enumerate()
        .map(|(i, n)| crate::popup::Item::new(i + 1, n))
        .collect();
    let theme = Theme::current(cfg.bar.theme, false);
    let i = crate::popup::show(items, theme)?;
    names.get(i.checked_sub(1)?).cloned()
}

type StartupList = Option<(std::time::Instant, Vec<crate::startup::Program>)>;
thread_local! {
    static STARTUP_LIST: RefCell<StartupList> = const { RefCell::new(None) };
}

/// The startup apps, on or off. Read again after half a minute at most: the
/// settings search asks on every key typed.
fn startup_programs() -> Vec<crate::startup::Program> {
    use std::time::{Duration, Instant};
    STARTUP_LIST.with(|l| {
        let mut l = l.borrow_mut();
        match &*l {
            Some((at, list)) if at.elapsed() < Duration::from_secs(30) => list.clone(),
            _ => {
                let list = crate::startup::programs();
                *l = Some((Instant::now(), list.clone()));
                list
            }
        }
    })
}

fn str_array(list: &[String]) -> toml_edit::Value {
    let mut a = toml_edit::Array::new();
    for s in list {
        a.push(s.as_str());
    }
    toml_edit::Value::Array(a)
}

// ---------- Hotkey names ----------

fn key_name(vk: VIRTUAL_KEY) -> Option<String> {
    let v = vk.0;
    let s = match vk {
        _ if (0x41..=0x5A).contains(&v) || (0x30..=0x39).contains(&v) => {
            (v as u8 as char).to_string()
        }
        _ if (VK_F1.0..=VK_F24.0).contains(&v) => format!("F{}", v - VK_F1.0 + 1),
        VK_OEM_3 => "`".into(),
        VK_OEM_MINUS => "-".into(),
        VK_OEM_PLUS => "=".into(),
        VK_OEM_4 => "[".into(),
        VK_OEM_6 => "]".into(),
        VK_OEM_1 => ";".into(),
        VK_OEM_7 => "'".into(),
        VK_OEM_COMMA => ",".into(),
        VK_OEM_PERIOD => ".".into(),
        VK_OEM_2 => "/".into(),
        VK_OEM_5 => "\\".into(),
        VK_SPACE => "Space".into(),
        VK_TAB => "Tab".into(),
        VK_RETURN => "Enter".into(),
        VK_ESCAPE => "Esc".into(),
        VK_UP => "Up".into(),
        VK_DOWN => "Down".into(),
        VK_LEFT => "Left".into(),
        VK_RIGHT => "Right".into(),
        VK_HOME => "Home".into(),
        VK_END => "End".into(),
        VK_PRIOR => "PageUp".into(),
        VK_NEXT => "PageDown".into(),
        VK_INSERT => "Insert".into(),
        VK_DELETE => "Delete".into(),
        VK_BACK => "Backspace".into(),
        VK_PAUSE => "Pause".into(),
        _ => return None,
    };
    Some(s)
}

fn is_modifier(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

fn down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

const HOTKEYS: [(&str, &str, &str); 10] = [
    (
        "menu",
        "Cursor menu",
        "Everything: windows, apps, quick settings",
    ),
    ("windows", "Open windows", "Switch between open windows"),
    (
        "quick_settings",
        "Quick settings",
        "Volume, brightness, media, power",
    ),
    ("apps", "Apps", "Search and start apps"),
    ("layout", "Layout", "Snap the active window"),
    (
        "zone_editor",
        "Zone editor",
        "Edit the zones of the monitor under the pointer",
    ),
    (
        "mixer",
        "Volume mixer",
        "Every device and app, with its own volume",
    ),
    (
        "clipboard",
        "Clipboard history",
        "Recent copies and pinned snippets, at the pointer",
    ),
    (
        "notes",
        "Quick notes",
        "A note you can jot in, at the pointer",
    ),
    (
        "escape_hatch",
        "Escape hatch",
        "Brings back the Windows taskbar and pauses Beckon; press again to resume",
    ),
];

fn hotkey_value(cfg: &Config, key: &str) -> String {
    if let Some(name) = key.strip_prefix("profile:") {
        return crate::profiles::list()
            .into_iter()
            .find(|p| p.name == name)
            .map(|p| p.hotkey)
            .unwrap_or_default();
    }
    let h = &cfg.hotkeys;
    match key {
        "menu" => &h.menu,
        "windows" => &h.windows,
        "quick_settings" => &h.quick_settings,
        "apps" => &h.apps,
        "layout" => &h.layout,
        "zone_editor" => &h.zone_editor,
        "mixer" => &h.mixer,
        "clipboard" => &h.clipboard,
        "notes" => &h.notes,
        _ => &h.escape_hatch,
    }
    .clone()
}

// ---------- Pages ----------

impl Settings {
    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn rebuild(&mut self) {
        self.rows = self.build_rows();
        self.hotkey_shown = (self.recording.clone(), self.hotkey_warn.clone());
    }

    fn build_rows(&self) -> Vec<Row> {
        let q = self.search.as_str().trim().to_lowercase();
        if q.is_empty() {
            self.page_rows(self.page)
        } else {
            self.search_rows(&q)
        }
    }

    /// Every setting whose name, description, section or page matches all the
    /// words typed, grouped under its page. The controls work right here; the
    /// page heading opens the page with the matches highlighted.
    fn search_rows(&self, q: &str) -> Vec<Row> {
        let words: Vec<&str> = q.split_whitespace().collect();
        let mut out = Vec::new();
        for (pi, (pg, label, _)) in PAGES.iter().enumerate() {
            let mut section = String::new();
            let mut hits = Vec::new();
            for row in self.page_rows(*pg) {
                if matches!(row.ctl, Ctl::Header) {
                    section.clone_from(&row.title);
                    continue;
                }
                if matches!(row.ctl, Ctl::Note) && row.desc.is_empty() {
                    continue;
                }
                let hay = format!(
                    "{} {} {} {} {}",
                    row.title,
                    row.desc,
                    section,
                    label,
                    keywords(&row)
                )
                .to_lowercase();
                if words.iter().all(|w| hay.contains(w)) {
                    hits.push(row);
                }
            }
            if !hits.is_empty() {
                out.push(row(label, "", Ctl::Header, Act::GoTo(pi)));
                out.extend(hits);
            }
        }
        if out.is_empty() {
            out.push(row(
                "No settings match",
                "Try another word",
                Ctl::Note,
                Act::None,
            ));
        }
        out
    }

    fn page_rows(&self, page: Page) -> Vec<Row> {
        let c = &self.cfg;
        let mut r = Vec::new();
        match page {
            Page::Bar => {
                let modes = [
                    ("centered", "Centered"),
                    ("floating", "Floating"),
                    ("docked", "Docked"),
                    ("off", "Off"),
                ];
                r.push(header("Layout"));
                r.push(choice(
                    "Bar style",
                    "Centered is a compact pill in the middle; floating spans the screen with a gap; docked reserves space",
                    &modes,
                    &name_of(&c.bar.mode),
                    &["bar", "mode"],
                ));
                r.push(choice(
                    "Screen edge",
                    "",
                    &[("bottom", "Bottom"), ("top", "Top")],
                    &name_of(&c.bar.edge),
                    &["bar", "edge"],
                ));
                let mons = monitors::all();
                if !mons.is_empty() {
                    r.push(header("Per monitor"));
                    let sel = mons
                        .iter()
                        .find(|m| m.number == self.bar_monitor)
                        .unwrap_or(&mons[0]);
                    let n = sel.number;
                    let key = n.to_string();
                    let o: Vec<(String, String)> = mons
                        .iter()
                        .map(|m| {
                            (
                                m.number.to_string(),
                                format!(
                                    "{} ({}×{})",
                                    m.number,
                                    m.rect.right - m.rect.left,
                                    m.rect.bottom - m.rect.top
                                ),
                            )
                        })
                        .collect();
                    r.push(row(
                        "Monitor",
                        "Pick a monitor to give its bar its own layout. 1 is the leftmost",
                        Ctl::Choice(o, key.clone()),
                        Act::PickMonitor,
                    ));
                    let l = c.bar.layout_for(n);
                    let mode = l
                        .mode
                        .or_else(|| c.bar.monitors.get(&key).copied())
                        .map_or_else(|| "default".into(), |m| name_of(&m));
                    let mut mo = vec![("default", "Same as above")];
                    mo.extend(modes);
                    r.push(row(
                        "Style on this monitor",
                        "",
                        Ctl::Choice(opts(&mo), mode),
                        Act::MonitorMode(n),
                    ));
                    let edge = l.edge.map_or_else(|| "default".into(), |e| name_of(&e));
                    r.push(row(
                        "Edge on this monitor",
                        "",
                        Ctl::Choice(
                            opts(&[
                                ("default", "Same as above"),
                                ("bottom", "Bottom"),
                                ("top", "Top"),
                            ]),
                            edge,
                        ),
                        Act::SetOrRemove(path(&["bar", "layouts", &key, "edge"])),
                    ));
                    let tri = |v: Option<bool>| match v {
                        None => "default".to_string(),
                        Some(true) => "show".into(),
                        Some(false) => "hide".into(),
                    };
                    let main = sel.rect.left == 0 && sel.rect.top == 0;
                    for (part, title, def, v) in [
                        ("pins", "Pins on this monitor", true, l.pins),
                        (
                            "tray",
                            "Tray icons on this monitor",
                            main || c.bar.tray_on_all_monitors,
                            l.tray,
                        ),
                        ("clock", "Clock on this monitor", true, l.clock),
                    ] {
                        let d = if def {
                            "Default (shown)"
                        } else {
                            "Default (hidden)"
                        };
                        r.push(row(
                            title,
                            "",
                            Ctl::Choice(
                                opts(&[("default", d), ("show", "Show"), ("hide", "Hide")]),
                                tri(v),
                            ),
                            Act::BoolOrRemove(path(&["bar", "layouts", &key, part])),
                        ));
                    }
                }
                r.push(number(
                    "Height",
                    "24 to 64",
                    c.bar.height as i64,
                    "px",
                    &["bar", "height"],
                    24,
                    64,
                    2,
                ));
                r.push(number(
                    "Centered bar width limit",
                    "Past this share of the monitor, icons shrink and then overflow",
                    c.bar.centered_max_width_pct as i64,
                    "%",
                    &["bar", "centered_max_width_pct"],
                    20,
                    100,
                    5,
                ));
                r.push(header("Hiding"));
                r.push(toggle(
                    "Hide when not in use",
                    "Centered and floating bars slide away; touch the screen edge to bring them back",
                    c.bar.auto_hide,
                    &["bar", "auto_hide"],
                ));
                r.push(toggle(
                    "Only hide when a window overlaps the bar",
                    "Smart hide: stays visible over an empty desktop",
                    c.bar.smart_hide,
                    &["bar", "smart_hide"],
                ));
                r.push(number(
                    "Hide after",
                    "How long after the pointer leaves",
                    c.bar.hide_delay_ms as i64,
                    "ms",
                    &["bar", "hide_delay_ms"],
                    100,
                    5000,
                    50,
                ));
                r.push(toggle(
                    "Hide while typing",
                    "Typing in another app slides a centered or floating bar on that monitor away at once",
                    c.bar.hide_while_typing,
                    &["bar", "hide_while_typing"],
                ));
                r.push(header("Look"));
                r.push(choice(
                    "Theme",
                    "",
                    &[("system", "System"), ("dark", "Dark"), ("light", "Light")],
                    &name_of(&c.bar.theme),
                    &["bar", "theme"],
                ));
                r.push(toggle(
                    "Blur behind the bar",
                    "Needs Windows transparency effects",
                    c.bar.blur,
                    &["bar", "blur"],
                ));
                r.push(toggle(
                    "Show the date",
                    "Docked and floating bars; the centered bar shows it on hover",
                    c.bar.show_date,
                    &["bar", "show_date"],
                ));
                r.push(toggle(
                    "Microphone and camera in use",
                    "A microphone or camera icon with an orange dot while an app uses them. Click mutes the microphone",
                    c.bar.privacy_dot,
                    &["bar", "privacy_dot"],
                ));
                r.push(header("Tasks"));
                r.push(toggle(
                    "Performance widget",
                    "CPU, graphics and memory use on the bar, updated every 2 seconds. Click for Task Manager",
                    c.bar.perf_widget,
                    &["bar", "perf_widget"],
                ));
                r.push(toggle(
                    "Network speed in the widget",
                    "Adds download and upload speed of your network adapters",
                    c.bar.perf_network,
                    &["bar", "perf_network"],
                ));
                r.push(toggle(
                    "Group windows of the same app",
                    "One button per app with a window count; a pinned app's windows show on its pin. Click steps through them, middle-click opens a new one",
                    c.bar.group_windows,
                    &["bar", "group_windows"],
                ));
                r.push(toggle(
                    "Live previews",
                    "Hover a window's button to see it (all its windows when grouped)",
                    c.bar.previews,
                    &["bar", "previews"],
                ));
                r.push(toggle(
                    "Keep window snapshots for previews",
                    "Remembers a small picture of each window (in memory only) so previews of minimized windows and windows on other desktops aren't blank",
                    c.bar.snapshots,
                    &["bar", "snapshots"],
                ));
                r.push(toggle(
                    "Audio controls on previews",
                    "Mute, volume and a level meter on the preview of a window whose app is playing sound (the whole app's volume)",
                    c.bar.preview_audio,
                    &["bar", "preview_audio"],
                ));
                r.push(toggle(
                    "Peek at windows",
                    "Rest on a preview for a second to see that window alone; the others turn to glass until you move away",
                    c.bar.peek,
                    &["bar", "peek"],
                ));
                r.push(toggle(
                    "Show unread badges from apps",
                    "The marker apps put on their taskbar button, like Discord's red dot or ping count",
                    c.bar.app_badges,
                    &["bar", "app_badges"],
                ));
                r.push(toggle(
                    "Show progress on buttons",
                    "Downloads, copies and installs show their progress on the app's button: green, yellow when paused, red on error",
                    c.bar.app_progress,
                    &["bar", "app_progress"],
                ));
                r.push(toggle(
                    "Highlight windows asking for attention",
                    "An orange tint on a window that flashes for attention until you switch to it",
                    c.bar.attention,
                    &["bar", "attention"],
                ));
                r.push(toggle(
                    "Compact player on the bar",
                    "Cover, song and play/pause while something plays",
                    c.bar.media_player,
                    &["bar", "media_player"],
                ));
                r.push(toggle(
                    "Virtual desktop button",
                    "Shows when you have two or more desktops; click to switch, scroll to step through them",
                    c.bar.show_desktops,
                    &["bar", "show_desktops"],
                ));
                r.push(toggle(
                    "Windows from every desktop",
                    "Off: each bar lists only the current desktop's windows",
                    c.bar.all_desktops,
                    &["bar", "all_desktops"],
                ));
                r.push(toggle(
                    "Window titles on task buttons",
                    "Docked and floating bars; the centered bar is always icons only",
                    c.bar.task_labels,
                    &["bar", "task_labels"],
                ));
                r.push(choice(
                    "Windows on each bar",
                    "",
                    &[("monitor", "This monitor's"), ("all", "All")],
                    &name_of(&c.bar.task_scope),
                    &["bar", "task_scope"],
                ));
                r.push(toggle(
                    "Tray icons on every bar",
                    "Off: only on the main monitor",
                    c.bar.tray_on_all_monitors,
                    &["bar", "tray_on_all_monitors"],
                ));
                r.push(toggle(
                    "Volume icon",
                    "Click for the volume mixer, scroll to change the volume, middle-click to mute",
                    c.bar.volume_icon,
                    &["bar", "volume_icon"],
                ));
                r.push(toggle(
                    "Batteries",
                    "Battery levels of connected devices, and the PC's own if it has one. Red at 20% or less. Click for the Windows settings",
                    c.bar.batteries,
                    &["bar", "batteries"],
                ));
                r.push(toggle(
                    "Mixer shows every output device",
                    "Off: only the default device and its apps",
                    c.mixer.all_devices,
                    &["mixer", "all_devices"],
                ));
                r.push(toggle(
                    "App volumes in quick settings",
                    "A slider for each app that made sound in the last 30 seconds. Alt+wheel over a window button changes its app's volume",
                    c.mixer.quick_apps,
                    &["mixer", "quick_apps"],
                ));
                r.push(toggle(
                    "Bluetooth battery levels",
                    "Reads the battery of connected Bluetooth devices, for the bar, the cursor menu and the mixer",
                    c.mixer.bluetooth_battery,
                    &["mixer", "bluetooth_battery"],
                ));
            }
            Page::Start => {
                r.push(toggle(
                    "Windows key opens Beckon's start menu",
                    "Off: the Windows key keeps opening Windows Start",
                    c.windows_shortcuts.start,
                    &["windows_shortcuts", "start"],
                ));
                r.push(row(
                    "Pinned shortcuts",
                    "Add, reorder, rename and remove them on the Pins page",
                    Ctl::Note,
                    Act::None,
                ));
                r.push(toggle(
                    "Show what's playing",
                    "Song, cover and play/pause above the footer while music or video plays",
                    c.start.show_media,
                    &["start", "show_media"],
                ));
                r.push(header("Search"));
                r.push(toggle(
                    "Start typing on the desktop to search",
                    "When the desktop is in front, letters and digits open the start menu with what you type",
                    c.search.type_on_desktop,
                    &["search", "type_on_desktop"],
                ));
                r.push(toggle(
                    "Search files",
                    "Your folders, through the Windows Search index and Beckon's own index",
                    c.search.files,
                    &["search", "files"],
                ));
                r.push(toggle(
                    "Search browser tabs",
                    "Edge, Chrome, Brave, Vivaldi, Opera and Firefox",
                    c.search.tabs,
                    &["search", "tabs"],
                ));
                r.push(toggle(
                    "Search Settings pages",
                    "",
                    c.search.settings,
                    &["search", "settings"],
                ));
                r.push(toggle(
                    "Learn from what you open",
                    "Apps and files you use often or used lately come first. Kept on this PC, without window titles or what you type",
                    c.search.learn,
                    &["search", "learn"],
                ));
                let learned = match crate::learn::count() {
                    0 => "Nothing yet".to_string(),
                    1 => "1 app, file or page so far".to_string(),
                    n => format!("{n} apps, files and pages so far"),
                };
                r.push(row(
                    "What it learned",
                    &learned,
                    Ctl::Buttons(vec!["Forget".into()]),
                    Act::ForgetOpened,
                ));
                footer_rows(&mut r, &c.footer);
            }
            Page::Pins => {
                let pins = crate::pins::Pins::load();
                let edit = |t: EditTarget| {
                    self.editing
                        .as_ref()
                        .filter(|(e, _)| *e == t)
                        .map(|(_, text)| Ctl::Edit(text.to_string()))
                };
                let pin_buttons = || {
                    Ctl::Buttons(vec![
                        "Up".into(),
                        "Down".into(),
                        "Rename".into(),
                        "Remove".into(),
                    ])
                };
                r.push(header("Start menu"));
                if pins.start.is_empty() {
                    r.push(row(
                        "Nothing pinned yet",
                        "Right-click an app in the start menu and choose Pin to Start",
                        Ctl::Note,
                        Act::None,
                    ));
                }
                for (i, p) in pins.start.iter().enumerate() {
                    r.push(row(
                        &p.name,
                        &p.target,
                        edit(EditTarget::Start(i)).unwrap_or_else(pin_buttons),
                        Act::StartPin(i),
                    ));
                }
                r.push(row(
                    "Add to the start menu",
                    "Any file, folder or shortcut",
                    Ctl::Buttons(vec!["Add file…".into(), "Add folder…".into()]),
                    Act::StartPinAdd,
                ));
                r.push(header("Bar"));
                r.push(toggle(
                    "Open folder lists on hover",
                    "Off: click a folder or group on the bar to open its list",
                    c.bar.folder_open_on_hover,
                    &["bar", "folder_open_on_hover"],
                ));
                if pins.bar.is_empty() {
                    r.push(row(
                        "Nothing pinned to the bar yet",
                        "Pin a folder to get a list of its shortcuts right on the bar",
                        Ctl::Note,
                        Act::None,
                    ));
                }
                for (i, p) in pins.bar.iter().enumerate() {
                    let desc = if p.group {
                        format!("Group of {} shortcuts", p.items.len())
                    } else {
                        p.target.clone()
                    };
                    r.push(row(
                        &p.name,
                        &desc,
                        edit(EditTarget::Bar(i)).unwrap_or_else(pin_buttons),
                        Act::BarPin(i),
                    ));
                    if p.group {
                        for (k, item) in p.items.iter().enumerate() {
                            r.push(row(
                                &format!("      {}", item.name),
                                &item.target,
                                Ctl::Buttons(vec!["Remove".into()]),
                                Act::GroupItem(i, k),
                            ));
                        }
                        r.push(row(
                            &format!("      Add to {}", p.name),
                            "Or drop files on the group's icon on the bar",
                            Ctl::Buttons(vec!["Add file…".into(), "Add folder…".into()]),
                            Act::GroupAdd(i),
                        ));
                    }
                }
                r.push(row(
                    "Add to the bar",
                    "A folder opens as a list of its shortcuts; a group is a list you fill yourself",
                    Ctl::Buttons(vec!["Add folder…".into(), "Add file…".into(), "New group".into()]),
                    Act::BarAdd,
                ));
            }
            Page::Menu => {
                r.push(choice(
                    "Open the menu with",
                    "The menu opens at the pointer",
                    &[
                        ("right", "Double right-click"),
                        ("wheel", "Double wheel click"),
                        ("off", "Off"),
                    ],
                    c.mouse.menu_click().as_str(),
                    &["mouse", "menu_click"],
                ));
                r.push(toggle(
                    "Right-click the desktop to open the menu",
                    "One right-click on empty desktop is enough. Shift+right-click still opens Explorer's desktop menu",
                    c.mouse.desktop_right_click,
                    &["mouse", "desktop_right_click"],
                ));
                r.push(number(
                    "Menu width",
                    "",
                    c.menu.width as i64,
                    "px",
                    &["menu", "width"],
                    320,
                    800,
                    20,
                ));
                r.push(header("Pinned apps"));
                r.push(row(
                    "The bar's pins",
                    "The menu shows the bar's pins at the bottom; pin, unpin and reorder them on the bar or the Bar page",
                    Ctl::Note,
                    Act::None,
                ));
                footer_rows(&mut r, &c.footer);
            }
            Page::Look => {
                r.push(header("Theme"));
                r.push(choice(
                    "Accent colour",
                    "Highlights, switches and the active-window line",
                    &[
                        ("windows", "Windows"),
                        ("wallpaper", "Wallpaper"),
                        ("custom", "Custom"),
                    ],
                    &c.theme.accent,
                    &["theme", "accent"],
                ));
                let color_ctl = self
                    .editing
                    .as_ref()
                    .filter(|(e, _)| *e == EditTarget::CustomColor)
                    .map_or_else(
                        || Ctl::Buttons(vec!["Change".into(), "Reset".into()]),
                        |(_, t)| Ctl::Edit(t.to_string()),
                    );
                r.push(row(
                    "Custom colour",
                    &format!(
                        "{} (hex, used when the accent is Custom)",
                        c.theme.custom_color
                    ),
                    color_ctl,
                    Act::CustomColor,
                ));
                r.push(choice(
                    "Translucency",
                    "See-through bar and panels. System follows Windows' transparency effects",
                    &[
                        ("system", "System"),
                        ("off", "Off"),
                        ("light", "Light"),
                        ("strong", "Strong"),
                    ],
                    &c.theme.translucency,
                    &["theme", "translucency"],
                ));
                r.push(choice(
                    "Animations",
                    "Bars slide, panels and highlights fade. Windows follows its animation effects switch",
                    &[("on", "On"), ("windows", "Windows"), ("off", "Off")],
                    &name_of(&c.general.animations),
                    &["general", "animations"],
                ));
                r.push(header("Sizes"));
                r.push(choice(
                    "Spacing",
                    "Row and tile heights in the menus",
                    &[
                        ("compact", "Compact"),
                        ("normal", "Normal"),
                        ("large", "Large"),
                    ],
                    &name_of(&c.general.density),
                    &["general", "density"],
                ));
                r.push(number(
                    "Text size",
                    "In menus, the start menu and the bar",
                    c.general.text_scale as i64,
                    "%",
                    &["general", "text_scale"],
                    80,
                    150,
                    5,
                ));
                r.push(toggle(
                    "Bar icons fit the bar",
                    "Icons grow with the bar height; turn off to pick a size below",
                    c.bar.auto_icon_size,
                    &["bar", "auto_icon_size"],
                ));
                r.push(number(
                    "Bar icon size",
                    "Used when icons don't fit the bar automatically",
                    c.bar.icon_size as i64,
                    "px",
                    &["bar", "icon_size"],
                    12,
                    48,
                    2,
                ));
                r.push(number(
                    "Bar button width",
                    "0 sizes buttons to the bar height",
                    c.bar.button_width as i64,
                    "px",
                    &["bar", "button_width"],
                    0,
                    160,
                    4,
                ));
                r.push(number(
                    "Cursor menu width",
                    "",
                    c.menu.width as i64,
                    "px",
                    &["menu", "width"],
                    320,
                    800,
                    20,
                ));
                r.push(number(
                    "Start menu width",
                    "",
                    c.start.width as i64,
                    "px",
                    &["start", "width"],
                    400,
                    1200,
                    20,
                ));
                r.push(number(
                    "Start menu height",
                    "",
                    c.start.height as i64,
                    "px",
                    &["start", "height"],
                    400,
                    1200,
                    20,
                ));
                r.push(header("Safety"));
                r.push(number(
                    "Presses to lock, sign out, restart, shut down or quit",
                    "3 means two confirmations; presses closer than 0.3 s count once",
                    c.general.confirm_presses as i64,
                    "",
                    &["general", "confirm_presses"],
                    1,
                    5,
                    1,
                ));
                r.push(header("Cursor menu sections"));
                list_rows(
                    &mut r,
                    &["menu", "sections"],
                    &[
                        ("windows", "Open windows"),
                        ("desktops", "Virtual desktops"),
                        ("quick", "Quick settings"),
                        ("apps", "Apps"),
                        ("search", "Files, tabs and Settings pages"),
                        ("commands", "Commands"),
                    ],
                    &c.menu.sections,
                );
                r.push(header("Quick settings tiles"));
                list_rows(
                    &mut r,
                    &["menu", "quick_tiles"],
                    &[
                        ("dark_mode", "Dark mode"),
                        ("night_light", "Night light"),
                        ("wifi", "Wi-Fi"),
                        ("bluetooth", "Bluetooth"),
                        ("dnd", "Do not disturb"),
                        ("hdr", "HDR (one tile per display)"),
                        ("profiles", "Profiles (one tile each)"),
                        ("mute", "Mute"),
                    ],
                    &c.menu.quick_tiles,
                );
                r.push(header("Start menu"));
                r.push(toggle(
                    "Show your name and picture",
                    "",
                    c.start.show_user,
                    &["start", "show_user"],
                ));
                list_rows(
                    &mut r,
                    &["start", "sections"],
                    &[("pinned", "Pinned"), ("all_apps", "All apps")],
                    &c.start.sections,
                );
            }
            Page::Hotkeys => {
                r.push(row(
                    "Click a shortcut, then press the new keys",
                    "Esc cancels, Backspace turns a shortcut off",
                    Ctl::Note,
                    Act::None,
                ));
                for (key, title, desc) in HOTKEYS {
                    let warn = self
                        .hotkey_warn
                        .as_ref()
                        .filter(|(k, _)| k == key)
                        .map(|(_, t)| t.clone());
                    let shown = if self.recording.as_deref() == Some(key) {
                        "Press keys…".to_string()
                    } else {
                        hotkey_value(c, key)
                    };
                    r.push(row(
                        title,
                        &warn.unwrap_or_else(|| desc.to_string()),
                        Ctl::Hotkey(shown),
                        Act::Hotkey(key.to_string()),
                    ));
                }
                r.push(header("Clipboard"));
                r.push(toggle(
                    "Clipboard history",
                    "Keep the last 50 copies (in memory only, cleared when Beckon quits). Copies that apps mark as private are skipped",
                    c.clipboard.history,
                    &["clipboard", "history"],
                ));
                r.push(header("Alt+Tab"));
                r.push(toggle(
                    "Beckon's Alt+Tab",
                    "Live previews of every window, grouped by monitor. Arrows move, Delete closes, D switches desktops, Esc cancels. Full-screen games keep Windows' Alt+Tab",
                    c.windows_shortcuts.alt_tab,
                    &["windows_shortcuts", "alt_tab"],
                ));
                r.push(toggle(
                    "Show windows from all desktops",
                    "Otherwise only this desktop's windows are listed at first; press D to switch",
                    c.windows_shortcuts.alt_tab_all_desktops,
                    &["windows_shortcuts", "alt_tab_all_desktops"],
                ));
                r.push(choice(
                    "Windows key opens Start",
                    "Where the start menu and the bar come up when you press the Windows key",
                    &[
                        ("pointer_monitor", "Pointer's monitor"),
                        ("focused", "Focused window's monitor"),
                        ("pointer", "At the pointer"),
                    ],
                    &c.windows_shortcuts.start_position,
                    &["windows_shortcuts", "start_position"],
                ));
                r.push(toggle(
                    "Beckon volume pop-up (replaces Windows')",
                    "The volume keys change the volume in 2% steps and show Beckon's pop-up above the bar; it also shows for changes made elsewhere",
                    c.windows_shortcuts.volume_osd,
                    &["windows_shortcuts", "volume_osd"],
                ));
                r.push(header("Windows shortcuts"));
                r.push(row(
                    "Beckon answers these instead of Windows",
                    "Turn one off to give it back. Win+L, Win+D, Win+E, Win+X and Win+Tab always stay with Windows",
                    Ctl::Note,
                    Act::None,
                ));
                let w = &c.windows_shortcuts;
                for (on, title, desc, key) in [
                    (w.start, "Win", "Beckon's start menu", "start"),
                    (
                        w.notifications,
                        "Win+N",
                        "Beckon's notifications",
                        "notifications",
                    ),
                    (
                        w.quick_settings,
                        "Win+A",
                        "Beckon's quick settings",
                        "quick_settings",
                    ),
                    (
                        w.search,
                        "Win+S and Win+Q",
                        "Start menu, ready to search",
                        "search",
                    ),
                    (
                        w.numbers,
                        "Win+1 to Win+9",
                        "Open or switch to that bar item, counting from the left",
                        "numbers",
                    ),
                    (w.tray, "Win+B", "Tray icons", "tray"),
                    (
                        w.tasks,
                        "Win+T",
                        "Step through the window buttons, release Win to switch",
                        "tasks",
                    ),
                    (
                        w.calendar,
                        "Win+Alt+D",
                        "Calendar and notifications panel",
                        "calendar",
                    ),
                    (
                        w.clipboard,
                        "Win+V",
                        "Beckon's clipboard history instead of Windows'",
                        "clipboard",
                    ),
                ] {
                    r.push(toggle(title, desc, on, &["windows_shortcuts", key]));
                }
            }
            Page::Zones => {
                r.push(choice(
                    "Show zones while dragging a window",
                    "Let go over a zone, or on the line between two to cover both",
                    &[
                        ("click", "Right-click"),
                        ("shift", "Hold Shift"),
                        ("always", "Always"),
                        ("off", "Off"),
                    ],
                    c.mouse.zone_trigger().as_str(),
                    &["mouse", "zone_trigger"],
                ));
                r.push(number(
                    "Gap between zones",
                    "",
                    c.zones.gap as i64,
                    "px",
                    &["zones", "gap"],
                    0,
                    32,
                    2,
                ));
                r.push(toggle(
                    "Resize neighbors together",
                    "Dragging the edge between two windows in zones resizes both. The layout stays as it is",
                    c.zones.resize_together,
                    &["zones", "resize_together"],
                ));
                r.push(header("Layouts"));
                for m in monitors::all() {
                    let name = zones::layout_name(&m);
                    let label = zones::choices(&m)
                        .into_iter()
                        .find(|(n, _)| *n == name)
                        .map_or_else(|| "Custom".into(), |(_, l)| l);
                    r.push(row(
                        &format!("Monitor {}", m.number),
                        &label,
                        Ctl::Zones(zones::layout_for(&m)),
                        Act::ZoneMonitor(m.number),
                    ));
                }
            }
            Page::Tray => {
                r.push(toggle(
                    "Show tray icons on the bar",
                    "Turn off if an app's tray icon misbehaves",
                    c.tray.enabled,
                    &["tray", "enabled"],
                ));
                r.push(toggle(
                    "Show every icon",
                    "Off: only the icons below that are on, the rest behind the ^ button. You can also drag icons between the bar and the ^ pop-up",
                    c.tray.show_all,
                    &["tray", "show_all"],
                ));
                r.push(header("Icons on the bar"));
                let (a, b) = crate::tray::icons();
                let mut seen = std::collections::BTreeMap::new();
                for icon in a.iter().chain(b.iter()) {
                    if icon.exe.is_empty() {
                        continue;
                    }
                    seen.entry(icon.exe.to_lowercase()).or_insert((
                        icon.exe.clone(),
                        icon.tip.clone(),
                        icon.promoted,
                    ));
                }
                for p in &c.tray.pinned {
                    seen.entry(p.to_lowercase()).or_insert((
                        p.clone(),
                        "Not running".into(),
                        false,
                    ));
                }
                if seen.is_empty() {
                    r.push(row(
                        "No tray icons yet",
                        "Icons show up here while their apps run",
                        Ctl::Note,
                        Act::None,
                    ));
                }
                for (lower, (exe, tip, promoted)) in seen {
                    let pinned = c.tray.pinned.iter().any(|p| p.to_lowercase() == lower);
                    let desc = if promoted && !pinned {
                        "Shown because it is turned on in Windows Settings".to_string()
                    } else {
                        tip.lines().next().unwrap_or("").to_string()
                    };
                    r.push(row(
                        &exe,
                        &desc,
                        Ctl::Toggle(pinned || promoted),
                        Act::TrayPin(exe.clone()),
                    ));
                }
            }
            Page::Profiles => {
                r.push(row(
                    "Switch everything at once",
                    "A profile keeps the bar layout, game mode, volume, default output and input devices and app sound rules. Switch from quick settings, the Beckon button's right-click menu or a hotkey",
                    Ctl::Note,
                    Act::None,
                ));
                r.push(row(
                    "Save the current setup as a new profile",
                    "",
                    Ctl::Buttons(vec!["Save".into()]),
                    Act::ProfileSave,
                ));
                let active = crate::profiles::active();
                for p in crate::profiles::list() {
                    let on = active.as_deref() == Some(p.name.as_str());
                    r.push(header(&if on {
                        format!("{} (current)", p.name)
                    } else {
                        p.name.clone()
                    }));
                    let ctl = self
                        .editing
                        .as_ref()
                        .filter(|(e, _)| matches!(e, EditTarget::Profile(n) if *n == p.name))
                        .map_or_else(
                            || {
                                Ctl::Buttons(vec![
                                    "Switch".into(),
                                    "Update".into(),
                                    "Rename".into(),
                                    "Delete".into(),
                                ])
                            },
                            |(_, t)| Ctl::Edit(t.to_string()),
                        );
                    r.push(row(
                        &p.name,
                        &p.describe(),
                        ctl,
                        Act::Profile(p.name.clone()),
                    ));
                    let key = format!("profile:{}", p.name);
                    let shown = if self.recording.as_deref() == Some(key.as_str()) {
                        "Press keys…".to_string()
                    } else {
                        p.hotkey.clone()
                    };
                    let warn = self
                        .hotkey_warn
                        .as_ref()
                        .filter(|(k, _)| *k == key)
                        .map(|(_, w)| w.clone());
                    r.push(row(
                        "Hotkey",
                        &warn.unwrap_or_else(|| "Switches to this profile".into()),
                        Ctl::Hotkey(shown),
                        Act::Hotkey(key),
                    ));
                }
            }
            Page::Startup => self.startup_rows(&mut r),
            Page::Rules => {
                r.push(row(
                    "When an app opens its sound",
                    "Rules start an app muted, at a set volume or on another device. Make one in the volume mixer: right-click an app, Always do this",
                    Ctl::Note,
                    Act::None,
                ));
                crate::apprules::reload();
                let rules = crate::apprules::rules();
                if rules.is_empty() {
                    r.push(row("No rules yet", "", Ctl::Note, Act::None));
                }
                for (i, rule) in rules.iter().enumerate() {
                    let name = if rule.name.is_empty() {
                        rule.app
                            .rsplit('\\')
                            .next()
                            .unwrap_or(&rule.app)
                            .to_string()
                    } else {
                        rule.name.clone()
                    };
                    r.push(row(
                        &name,
                        &rule.describe(),
                        Ctl::Buttons(vec!["Remove".into()]),
                        Act::RuleRemove(i),
                    ));
                }
                r.push(row(
                    "Rules file",
                    "app_rules.toml in Beckon's settings folder, for editing by hand",
                    Ctl::Buttons(vec!["Open".into()]),
                    Act::RuleRemove(usize::MAX),
                ));
            }
            Page::Notifications => {
                r.push(header("Clock panel"));
                r.push(toggle(
                    "Calendar",
                    "A month calendar under your notifications (click the clock or the bell)",
                    c.clock.calendar,
                    &["clock", "calendar"],
                ));
                r.push(toggle(
                    "Calendar events",
                    "The selected day's events from Windows' calendar. Windows asks once for access",
                    c.clock.events,
                    &["clock", "events"],
                ));
                let city_ctl = self
                    .editing
                    .as_ref()
                    .filter(|(e, _)| *e == EditTarget::WeatherCity)
                    .map_or_else(
                        || Ctl::Buttons(vec!["Change".into(), "Clear".into()]),
                        |(_, t)| Ctl::Edit(t.to_string()),
                    );
                r.push(row(
                    "Weather city",
                    &if c.clock.weather_city.trim().is_empty() {
                        "Not set: no weather. Type a city, e.g. Berlin or Portland, US (Open-Meteo)"
                            .to_string()
                    } else {
                        format!("{} (weather from Open-Meteo)", c.clock.weather_city)
                    },
                    city_ctl,
                    Act::WeatherCity,
                ));
                r.push(toggle(
                    "Fahrenheit",
                    "Off: temperatures in °C",
                    c.clock.fahrenheit,
                    &["clock", "fahrenheit"],
                ));
                r.push(header("Do not disturb"));
                let times: Vec<(String, String)> = (0..48)
                    .map(|i| {
                        let t = format!("{:02}:{:02}", i / 2, (i % 2) * 30);
                        (t.clone(), t)
                    })
                    .collect();
                let time_opts: Vec<(&str, &str)> = times
                    .iter()
                    .map(|(a, b)| (a.as_str(), b.as_str()))
                    .collect();
                r.push(toggle(
                    "On a schedule",
                    "Turns Windows' Do not disturb on and off at set times. Changing it by hand in between is kept",
                    c.dnd.schedule,
                    &["dnd", "schedule"],
                ));
                if c.dnd.schedule {
                    r.push(choice(
                        "From",
                        "",
                        &time_opts,
                        &c.dnd.start,
                        &["dnd", "start"],
                    ));
                    r.push(choice("Until", "", &time_opts, &c.dnd.end, &["dnd", "end"]));
                    r.push(choice(
                        "Days",
                        "A span past midnight counts for the day it starts",
                        &[
                            ("every", "Every day"),
                            ("weekdays", "Weekdays"),
                            ("weekends", "Weekends"),
                        ],
                        &c.dnd.days,
                        &["dnd", "days"],
                    ));
                }
                r.push(toggle(
                    "During full-screen apps and games",
                    "Do not disturb while a full-screen app has the focus",
                    c.dnd.fullscreen,
                    &["dnd", "fullscreen"],
                ));
                r.push(header("Notifications"));
                let identity = crate::notify::has_identity();
                r.push(row(
                    "Package identity",
                    if identity {
                        "Registered: Beckon can read your notifications"
                    } else {
                        "Not registered. Install Beckon, or run packaging\\register.ps1, to see notifications in Beckon"
                    },
                    Ctl::Note,
                    Act::None,
                ));
                let (status, buttons) = match crate::notify::access() {
                    crate::notify::Access::Allowed => {
                        ("Allowed", vec!["Open Windows settings".to_string()])
                    }
                    crate::notify::Access::Denied => (
                        "Denied",
                        vec!["Ask again".into(), "Open Windows settings".into()],
                    ),
                    crate::notify::Access::NotAsked => (
                        "Not asked yet",
                        vec!["Allow access".into(), "Open Windows settings".into()],
                    ),
                    crate::notify::Access::NoIdentity => (
                        "Needs package identity",
                        vec!["Open Windows settings".into()],
                    ),
                };
                r.push(row(
                    "Notification access",
                    status,
                    Ctl::Buttons(buttons),
                    Act::NotifyAccess,
                ));
            }
            Page::About => {
                r.push(header("Install"));
                if crate::install::running_installed() {
                    r.push(row(
                        "Installed",
                        &crate::install::install_dir().display().to_string(),
                        Ctl::Buttons(vec!["Uninstall…".into()]),
                        Act::About(AboutAct::Uninstall),
                    ));
                } else {
                    let (title, desc) = if crate::install::is_installed() {
                        ("Update the installed Beckon", "Replaces the installed copy with this one; settings, pins and zones stay")
                    } else {
                        ("Install Beckon", "Copies Beckon to your account, adds it to Apps & features and starts it when you sign in")
                    };
                    r.push(row(
                        title,
                        desc,
                        Ctl::Buttons(vec!["Install".into()]),
                        Act::About(AboutAct::Install),
                    ));
                }
                r.push(toggle(
                    "Start Beckon when you sign in",
                    if crate::install::running_installed() {
                        ""
                    } else {
                        "Takes effect for the installed copy"
                    },
                    c.general.start_with_windows,
                    &["general", "start_with_windows"],
                ));
                r.push(header("Taskbar"));
                r.push(toggle(
                    "Replace the Windows taskbar",
                    "Off: the Windows taskbar stays and Beckon's bar sits beside it",
                    c.general.replace_taskbar,
                    &["general", "replace_taskbar"],
                ));
                r.push(toggle(
                    "Restart Beckon after a crash",
                    "Up to twice in 5 minutes",
                    c.general.restart_after_crash,
                    &["general", "restart_after_crash"],
                ));
                r.push(header("Shell"));
                if crate::shell::active() {
                    r.push(row(
                        "Beckon is your shell",
                        "Explorer is closed. Bring it back here or with Ctrl+Win+Alt+E",
                        Ctl::Buttons(vec!["Bring back Explorer".into()]),
                        Act::About(AboutAct::Shell),
                    ));
                } else {
                    r.push(row(
                        "Try Beckon as your shell",
                        "Closes Explorer until you sign out to save its memory and CPU. Ctrl+Win+Alt+E brings Explorer back",
                        Ctl::Buttons(vec!["Try now…".into()]),
                        Act::About(AboutAct::Shell),
                    ));
                }
                let on = crate::install::shell_at_sign_in();
                r.push(row(
                    "Sign in to Beckon",
                    if on {
                        "On: Windows starts Beckon instead of Explorer when you sign in"
                    } else {
                        "Start Beckon instead of Explorer every time you sign in (installed copy only)"
                    },
                    Ctl::Buttons(vec![if on { "Turn off…".into() } else { "Turn on…".into() }]),
                    Act::About(AboutAct::ShellAtSignIn),
                ));
                r.push(toggle(
                    "Desktop wallpaper",
                    "While Beckon is your shell: shows your Windows wallpaper instead of plain black, using a second small Beckon process. Off costs nothing",
                    c.desktop.wallpaper,
                    &["desktop", "wallpaper"],
                ));
                let monitors = crate::monitors::all();
                if c.desktop.wallpaper && monitors.len() > 1 {
                    for m in &monitors {
                        let Some(name) = crate::monitors::device_path(m.handle) else {
                            continue;
                        };
                        let own = c.desktop.pictures.get(&name);
                        r.push(row(
                            &format!("Wallpaper on monitor {}", m.number),
                            &match own.map(std::path::Path::new) {
                                Some(p) if p.is_file() => p.file_name().map_or_else(
                                    || p.display().to_string(),
                                    |n| n.to_string_lossy().into_owned(),
                                ),
                                Some(p) => format!(
                                    "{} is gone, so your Windows wallpaper shows",
                                    p.display()
                                ),
                                None => "Your Windows wallpaper".to_string(),
                            },
                            Ctl::Buttons(if own.is_some() {
                                vec!["Choose…".into(), "Reset".into()]
                            } else {
                                vec!["Choose…".into()]
                            }),
                            Act::Picture(name),
                        ));
                    }
                }
                r.push(toggle(
                    "Desktop icons",
                    "While Beckon is your shell: shows the files, folders and shortcuts on your desktop, in the same second process. Shift+right-click empty space for Windows' desktop menu",
                    c.desktop.icons,
                    &["desktop", "icons"],
                ));
                r.push(header("Games"));
                r.push(toggle(
                    "Stay hidden in full-screen apps and games",
                    "The bar stays down and the menu's double-click goes to the game. The Windows key still opens Beckon",
                    c.general.hide_in_fullscreen,
                    &["general", "hide_in_fullscreen"],
                ));
                r.push(toggle(
                    "The menu's double-click works in games",
                    "Off: games get every right and middle click, windowed ones too (games Windows' Game Bar knows, or installed from Steam, Epic, GOG, Xbox and other stores)",
                    c.general.middle_click_in_games,
                    &["general", "middle_click_in_games"],
                ));
                r.push(header("Quiet background apps while gaming"));
                r.push(toggle(
                    "Quiet these apps while gaming",
                    "While a game or other full-screen app has the focus, the apps below run in efficiency mode (like Task Manager's leaf): slower CPU, lower priority. They're back to normal 15 seconds after the game",
                    c.general.quiet_while_gaming,
                    &["general", "quiet_while_gaming"],
                ));
                r.push(toggle(
                    "Strong",
                    "Idle priority, exactly like Task Manager's efficiency mode. Off: Below normal priority",
                    c.general.quiet_strong,
                    &["general", "quiet_strong"],
                ));
                let admin = crate::quiet::needs_admin();
                for exe in &c.general.quiet_apps {
                    let k = crate::quiet::key(exe);
                    let desc = if !crate::quiet::allowed(&k) {
                        "A Windows program: never changed".to_string()
                    } else if admin.contains(&k) {
                        "Runs as admin, so Beckon can't change it".to_string()
                    } else {
                        String::new()
                    };
                    r.push(row(
                        exe,
                        &desc,
                        Ctl::Buttons(vec!["Remove".into()]),
                        Act::QuietRemove(exe.clone()),
                    ));
                }
                let n = crate::quiet::quieted_count();
                r.push(row(
                    "Add an app",
                    &if n > 0 {
                        format!("Quiet right now: {n} processes")
                    } else {
                        "Pick a running app, or browse for its program. Voice chat apps can stutter when quieted".to_string()
                    },
                    Ctl::Buttons(vec!["Running apps…".into(), "Browse…".into()]),
                    Act::QuietAdd,
                ));
                r.push(header("Help"));
                r.push(row(
                    "Report a problem",
                    "Makes one text file about Beckon and this PC for someone who can help. You read it first; Beckon doesn't send it",
                    Ctl::Buttons(vec!["Report…".into()]),
                    Act::About(AboutAct::Problem),
                ));
                r.push(header("Performance"));
                let m = crate::stats::memory();
                r.push(row(
                    "Startup and memory",
                    &format!(
                        "Ready {} after start · using {:.0} MB (peak {:.0} MB)",
                        crate::stats::ready_ms().map_or_else(
                            || "?".into(),
                            |ms| format!("{:.1} s", ms as f64 / 1000.0)
                        ),
                        m.working_mb,
                        m.peak_working_mb
                    ),
                    Ctl::Buttons(vec!["Copy report".into()]),
                    Act::About(AboutAct::Report),
                ));
                r.push(header("Files"));
                r.push(row(
                    "Settings and logs",
                    "config.toml, pins.toml and zones.toml, and the log files",
                    Ctl::Buttons(vec![
                        "Edit config.toml".into(),
                        "Settings folder".into(),
                        "Logs folder".into(),
                    ]),
                    Act::About(AboutAct::Folders),
                ));
                r.push(row(
                    "Back up or move your settings",
                    "Saves config, pins and zones to beckon-settings.zip; importing keeps the old files as .before-import",
                    Ctl::Buttons(vec!["Export…".into(), "Import…".into()]),
                    Act::About(AboutAct::Backup),
                ));
                r.push(header("Beckon"));
                let (title, desc, buttons): (String, String, Vec<String>) =
                    match crate::update::available() {
                        Some(u) => (
                            format!(
                                "Beckon {} — {} is available",
                                env!("CARGO_PKG_VERSION"),
                                u.version
                            ),
                            "Update downloads it from GitHub and restarts Beckon".into(),
                            vec!["Update".into(), "What's new".into()],
                        ),
                        None => (
                            format!("Beckon {}", crate::report::BUILD),
                            match crate::update::last_error() {
                                Some(e) => format!("Couldn't check for updates: {e}"),
                                None => "A taskbar for Windows 11".into(),
                            },
                            vec!["Check for updates".into()],
                        ),
                    };
                r.push(row(
                    &title,
                    &desc,
                    Ctl::Buttons(buttons),
                    Act::About(AboutAct::Update),
                ));
                r.push(toggle(
                    "Check for updates every day",
                    "Only tells you; nothing installs until you click Update",
                    c.general.check_updates,
                    &["general", "check_updates"],
                ));
                r.push(row(
                    "Pause Beckon",
                    "Brings back the Windows taskbar; the escape hatch hotkey resumes",
                    Ctl::Buttons(vec!["Pause".into(), "Quit Beckon".into()]),
                    Act::About(AboutAct::Pause),
                ));
            }
        }
        r
    }

    /// Every startup app, plus the ones with a choice or a window at the last
    /// sign-in, each with what happens to its window.
    fn startup_rows(&self, r: &mut Vec<Row>) {
        use crate::startup::Start;
        use crate::startwin::Rule;
        let programs = startup_programs();
        r.push(header("Apps that start at sign-in"));
        r.push(row(
            "Off always wins when Beckon is your shell",
            "Apps you turn off here stay off, even if they add themselves again. Windows' own switch is set too, except for apps installed for all users",
            Ctl::Note,
            Act::None,
        ));
        for p in &programs {
            let k = p.name.to_lowercase();
            let off_here = self
                .cfg
                .startup
                .off
                .iter()
                .any(|o| o.trim().to_lowercase() == k);
            let on = !off_here && matches!(p.start, Start::Yes(_));
            let desc = match p.start {
                _ if off_here => "Off".to_string(),
                Start::Yes(_) => "Starts at sign-in".into(),
                Start::Held => "Not started: you haven't opened it yet".into(),
                Start::No(why) => {
                    let mut why = why.chars();
                    let first = why.next().map(|c| c.to_ascii_uppercase());
                    first.into_iter().chain(why).collect()
                }
            };
            r.push(row(&p.name, &desc, Ctl::Toggle(on), Act::StartupApp(k)));
        }
        if programs.is_empty() {
            r.push(row("No startup apps found", "", Ctl::Note, Act::None));
        }
        let off = |exe: &str| {
            let k = crate::quiet::key(exe);
            self.cfg
                .startup
                .off
                .iter()
                .any(|o| crate::quiet::key(o) == k)
        };
        r.push(header("Their windows"));
        let rules = &self.cfg.startup.apps;
        r.push(row(
            "Windows that open at sign-in",
            "What Beckon does with each app's first window in the 5 minutes after you sign in, when Beckon is your shell. Apps you open yourself are left alone",
            Ctl::Note,
            Act::None,
        ));
        let seen = crate::startwin::last_sign_in();
        let mut apps: Vec<String> = programs
            .iter()
            .filter(|p| matches!(p.start, Start::Yes(_)) && !off(&p.name))
            .map(|p| p.name.clone())
            .filter(|n| crate::quiet::allowed(n))
            .collect();
        for exe in seen.iter().map(|s| &s.exe).chain(rules.keys()) {
            if !apps
                .iter()
                .any(|a| crate::quiet::key(a) == crate::quiet::key(exe))
            {
                apps.push(exe.clone());
            }
        }
        // The ones that opened a window come first, in the order they did.
        apps.sort_by_key(|a| {
            let k = crate::quiet::key(a);
            (
                seen.iter().position(|s| s.exe == k).unwrap_or(usize::MAX),
                k,
            )
        });
        for exe in &apps {
            let k = crate::quiet::key(exe);
            let desc = match seen.iter().find(|s| s.exe == k) {
                Some(s) => s.describe(),
                None => "No window at the last sign-in".into(),
            };
            // Keep the spelling a hand-written entry has, so it is changed
            // rather than doubled.
            let entry = rules
                .keys()
                .find(|a| crate::quiet::key(a) == k)
                .cloned()
                .unwrap_or(k);
            r.push(row(
                exe,
                &desc,
                Ctl::Choice(
                    opts(&Rule::OPTIONS),
                    crate::startwin::rule_for(rules, exe).name().to_string(),
                ),
                Act::Set(vec!["startup".into(), "apps".into(), entry]),
            ));
        }
        r.push(row(
            "Add an app",
            "For apps that something else starts, like a scheduled task. It starts as Minimized. Close to tray is for apps that keep running when you close their window",
            Ctl::Buttons(vec!["Running apps…".into(), "Browse…".into()]),
            Act::StartupAdd,
        ));
    }

    fn row_height(r: &Row) -> f32 {
        match r.ctl {
            Ctl::Header => HEADER_H,
            _ if r.desc.is_empty() => ROW_SHORT_H,
            Ctl::Zones(..) => ROW_H + 8.0,
            _ => ROW_H,
        }
    }

    fn render(&mut self) -> bool {
        let (wp, hp) = self.size_px;
        if wp <= 0 || hp <= 0 {
            return true;
        }
        if self.surface.is_none() {
            match Surface::new(self.hwnd, wp as u32, hp as u32) {
                Ok(s) => self.surface = Some(s),
                Err(e) => {
                    tracing::error!("settings surface failed: {e}");
                    return true;
                }
            }
        } else if let Some(s) = self.surface.as_mut() {
            if let Err(e) = s.resize(wp as u32, hp as u32) {
                tracing::error!("settings resize failed: {e}");
            }
        }
        let s = self.scale();
        let (w, h) = (wp as f32 / s, hp as f32 / s);
        let theme = self.theme;
        let bg = if theme.dark {
            Rgba::hex(0x202020, 1.0)
        } else {
            Rgba::hex(0xF3F3F3, 1.0)
        };
        let card = if theme.dark {
            Rgba::hex(0x2B2B2B, 1.0)
        } else {
            Rgba::hex(0xFFFFFF, 1.0)
        };
        let field = if theme.dark {
            Rgba::hex(0xFFFFFF, 0.08)
        } else {
            Rgba::hex(0x000000, 0.05)
        };
        let on_accent = if theme.dark {
            Rgba::hex(0x000000, 1.0)
        } else {
            Rgba::hex(0xFFFFFF, 1.0)
        };
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let mut hits: Vec<(RectF, Hit)> = Vec::new();
        let hover = self.hover;
        let page = self.page;
        let rows = &self.rows;
        let scroll = self.scroll;
        let recording = self.recording.clone();
        let edit_field = self.editing.as_ref().map(|(_, f)| f);
        let search = &self.search;
        let search_focus = self.search_focus;
        let searching = !search.as_str().trim().is_empty();
        let flash = &self.flash;
        let mut bar = self.bar;
        let mut content_h = 0.0;
        let ok = surface.draw(self.dpi as f32, |p| {
            p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 0.0, bg);

            // Navigation.
            p.glyph(crate::gear::GLYPH, RectF::new(PAD, 18.0, 18.0, 32.0), 18.0, theme.accent);
            p.text("Beckon Settings", RectF::new(PAD + 26.0, 18.0, NAV_W - PAD - 26.0, 32.0), 14.0, 600, false, theme.text);
            // Search box.
            let sb = RectF::new(12.0, 56.0, NAV_W - 24.0, 34.0);
            p.fill_round_rect(sb, 6.0, field);
            if search_focus {
                p.fill_round_rect(RectF::new(sb.x + 4.0, sb.y + sb.h - 2.0, sb.w - 8.0, 2.0), 1.0, theme.accent);
            } else if hover == Some(Hit::Search) {
                p.stroke_round_rect(sb, 6.0, theme.text_dim.fade(0.5), 1.0);
            }
            p.glyph('\u{E721}', RectF::new(sb.x + 6.0, sb.y, 22.0, sb.h), 12.0, theme.text_dim);
            let st = RectF::new(sb.x + 32.0, sb.y, sb.w - 40.0, sb.h);
            if search.as_str().is_empty() && !search_focus {
                p.text("Type to find a setting", st, 13.0, 400, false, theme.text_dim);
            } else {
                let style = crate::textbox::Style {
                    size: 13.0,
                    weight: 400,
                    text: theme.text,
                    selection: crate::textbox::selection_color(theme.accent),
                    caret: search_focus.then_some(theme.text),
                };
                crate::textbox::draw(p, search, st, &style);
            }
            hits.push((sb, Hit::Search));

            let mut y = 104.0;
            // Closer together when the window is low, to stay clear of the
            // "Show bar" switch below.
            let step = ((h - 64.0 - y) / PAGES.len() as f32).clamp(28.0, 40.0);
            for (i, (pg, label, g)) in PAGES.iter().enumerate() {
                let r = RectF::new(12.0, y, NAV_W - 24.0, step - 2.0);
                y += step;
                if *pg == page && !searching {
                    p.fill_round_rect(r, 6.0, theme.hover);
                    p.fill_round_rect(RectF::new(r.x, r.y + (r.h - 16.0) / 2.0, 3.0, 16.0), 1.5, theme.accent);
                } else if hover == Some(Hit::Nav(i)) {
                    p.fill_round_rect(r, 6.0, theme.hover.fade(0.6));
                }
                p.glyph(*g, RectF::new(r.x + 10.0, r.y, 24.0, r.h), 14.0, theme.text);
                p.text(label, RectF::new(r.x + 44.0, r.y, r.w - 50.0, r.h), 13.5, 400, false, theme.text);
                hits.push((r, Hit::Nav(i)));
            }

            // "Show bar" switch, on every page.
            let show = SHOW_BAR.with(|c| c.get());
            let sr = RectF::new(12.0, h - 56.0, NAV_W - 24.0, 40.0);
            if hover == Some(Hit::ShowBar) {
                p.fill_round_rect(sr, 6.0, theme.hover.fade(0.6));
            }
            p.text("Show bar", RectF::new(sr.x + 10.0, sr.y, sr.w - 70.0, sr.h), 13.0, 400, false, theme.text);
            let tr = RectF::new(sr.x + sr.w - 54.0, sr.y + 10.0, 44.0, 20.0);
            if show {
                p.fill_round_rect(tr, 10.0, theme.accent);
                p.fill_circle(tr.x + tr.w - 10.0, tr.y + 10.0, 6.0, on_accent);
            } else {
                p.stroke_round_rect(tr, 10.0, theme.text_dim, 1.0);
                p.fill_circle(tr.x + 10.0, tr.y + 10.0, 5.0, theme.text_dim);
            }
            hits.push((sr, Hit::ShowBar));

            // Page content.
            let cx = NAV_W + 8.0;
            let cw = w - cx - PAD;
            let title = if searching {
                "Search results"
            } else {
                PAGES.iter().find(|(pg, _, _)| *pg == page).map_or("", |(_, l, _)| *l)
            };
            let area = RectF::new(cx, 0.0, w - cx, h);
            p.push_clip(area);
            let mut y = 20.0 - scroll;
            p.text(title, RectF::new(cx, y, cw, 44.0), 26.0, 600, false, theme.text);
            y += 64.0;
            for (i, row) in rows.iter().enumerate() {
                let rh = Settings::row_height(row);
                let r = RectF::new(cx, y, cw, rh);
                y += rh + if matches!(row.ctl, Ctl::Header) { 0.0 } else { 4.0 };
                if r.y > h || r.y + r.h < 0.0 {
                    continue;
                }
                if matches!(row.ctl, Ctl::Header) {
                    p.text(&row.title, RectF::new(r.x + 2.0, r.y + 10.0, r.w, r.h - 10.0), 14.0, 600, false, theme.text);
                    if matches!(row.act, Act::GoTo(_)) {
                        let lr = RectF::new(r.x + r.w - 120.0, r.y + 10.0, 120.0, r.h - 10.0);
                        let c = if hover == Some(Hit::Ctl(i, 0)) { theme.accent } else { theme.text_dim };
                        p.text("Open page \u{203A}", lr, 12.5, 400, false, c);
                        hits.push((lr, Hit::Ctl(i, 0)));
                    }
                    continue;
                }
                p.fill_round_rect(r, 6.0, card);
                if flash.contains(&row.title) {
                    p.stroke_round_rect(r, 6.0, theme.accent, 2.0);
                }
                let ctl_w = control_width(p, &row.ctl);
                let tx = r.x + 18.0;
                let tw = (r.w - 36.0 - ctl_w - 16.0).max(80.0);
                if row.desc.is_empty() {
                    p.text(&row.title, RectF::new(tx, r.y, tw, r.h), 14.0, 400, false, theme.text);
                } else {
                    p.text(&row.title, RectF::new(tx, r.y + r.h / 2.0 - 22.0, tw, 22.0), 14.0, 400, false, theme.text);
                    p.text(&row.desc, RectF::new(tx, r.y + r.h / 2.0, tw, 20.0), 12.0, 400, false, theme.text_dim);
                }
                let cr = RectF::new(r.x + r.w - 18.0 - ctl_w, r.y + (r.h - CTL_H) / 2.0, ctl_w, CTL_H);
                let hov = |part: i32| hover == Some(Hit::Ctl(i, part));
                match &row.ctl {
                    Ctl::Header | Ctl::Note => {}
                    Ctl::Toggle(on) => {
                        let tr = RectF::new(cr.x + cr.w - 44.0, cr.y + 5.0, 44.0, 20.0);
                        let label = if *on { "On" } else { "Off" };
                        p.text(label, RectF::new(cr.x, cr.y, cr.w - 52.0, cr.h), 13.0, 400, false, theme.text);
                        if *on {
                            p.fill_round_rect(tr, 10.0, theme.accent);
                            p.fill_circle(tr.x + tr.w - 10.0, tr.y + 10.0, if hov(0) { 7.0 } else { 6.0 }, on_accent);
                        } else {
                            p.stroke_round_rect(tr, 10.0, theme.text_dim, 1.0);
                            p.fill_circle(tr.x + 10.0, tr.y + 10.0, if hov(0) { 6.0 } else { 5.0 }, theme.text_dim);
                        }
                        hits.push((cr, Hit::Ctl(i, 0)));
                    }
                    Ctl::Choice(options, cur) if options.len() > MAX_INLINE => {
                        p.fill_round_rect(cr, 5.0, if hov(PICK) { theme.hover } else { field });
                        let label = options.iter().find(|(v, _)| v == cur).map_or(cur, |(_, l)| l);
                        p.text(label, RectF::new(cr.x + 12.0, cr.y, cr.w - 40.0, cr.h), 13.0, 400, false, theme.text);
                        p.glyph('\u{E70D}', RectF::new(cr.x + cr.w - 30.0, cr.y, 24.0, cr.h), 10.0, theme.text_dim);
                        hits.push((cr, Hit::Ctl(i, PICK)));
                    }
                    Ctl::Choice(options, cur) => {
                        let mut x = cr.x;
                        for (k, (v, label)) in options.iter().enumerate() {
                            let bw = p.measure(label, 13.0, 400) + 24.0;
                            let br = RectF::new(x, cr.y, bw, cr.h);
                            x += bw + 4.0;
                            let selected = v == cur;
                            if selected {
                                p.fill_round_rect(br, 5.0, theme.accent);
                            } else {
                                p.fill_round_rect(br, 5.0, if hov(k as i32) { theme.hover } else { field });
                            }
                            p.text(label, br, 13.0, 400, true, if selected { on_accent } else { theme.text });
                            hits.push((br, Hit::Ctl(i, k as i32)));
                        }
                    }
                    Ctl::Number { value, unit } => {
                        let minus = RectF::new(cr.x, cr.y, 32.0, cr.h);
                        let plus = RectF::new(cr.x + cr.w - 32.0, cr.y, 32.0, cr.h);
                        for (part, r2, g) in [(-1, minus, '\u{E738}'), (1, plus, '\u{E710}')] {
                            p.fill_round_rect(r2, 5.0, if hov(part) { theme.hover } else { field });
                            p.glyph(g, r2, 11.0, theme.text);
                            hits.push((r2, Hit::Ctl(i, part)));
                        }
                        p.text(&format!("{value} {unit}"), RectF::new(minus.x + 32.0, cr.y, cr.w - 64.0, cr.h), 13.0, 400, true, theme.text);
                    }
                    Ctl::Hotkey(text) => {
                        let br = RectF::new(cr.x, cr.y, cr.w - 36.0, cr.h);
                        let rec = recording.is_some() && matches!(&row.act, Act::Hotkey(k) if recording.as_deref() == Some(k.as_str()));
                        if rec {
                            p.stroke_round_rect(br, 5.0, theme.accent, 2.0);
                        } else {
                            p.fill_round_rect(br, 5.0, if hov(0) { theme.hover } else { field });
                        }
                        let shown = if text.is_empty() { "Off" } else { text.as_str() };
                        p.text(shown, br, 13.0, if rec { 400 } else { 600 }, true, if text.is_empty() { theme.text_dim } else { theme.text });
                        hits.push((br, Hit::Ctl(i, 0)));
                        let xr = RectF::new(cr.x + cr.w - 32.0, cr.y, 32.0, cr.h);
                        if hov(1) {
                            p.fill_round_rect(xr, 5.0, theme.hover);
                        }
                        p.glyph('\u{E711}', xr, 10.0, theme.text_dim);
                        hits.push((xr, Hit::Ctl(i, 1)));
                    }
                    Ctl::Buttons(labels) => {
                        let mut x = cr.x;
                        for (k, label) in labels.iter().enumerate() {
                            let bw = p.measure(label, 13.0, 400) + 28.0;
                            let br = RectF::new(x, cr.y, bw, cr.h);
                            x += bw + 6.0;
                            p.fill_round_rect(br, 5.0, if hov(k as i32) { theme.hover } else { field });
                            p.text(label, br, 13.0, 400, true, theme.text);
                            hits.push((br, Hit::Ctl(i, k as i32)));
                        }
                    }
                    Ctl::Edit(text) => {
                        p.fill_round_rect(cr, 5.0, field);
                        p.stroke_round_rect(cr, 5.0, theme.accent, 2.0);
                        let tr = cr.inset(10.0, 0.0);
                        let style = crate::textbox::Style {
                            size: 13.0,
                            weight: 400,
                            text: theme.text,
                            selection: crate::textbox::selection_color(theme.accent),
                            caret: Some(theme.text),
                        };
                        match edit_field {
                            Some(f) => crate::textbox::draw(p, f, tr, &style),
                            None => p.text(text, tr, 13.0, 400, false, theme.text),
                        }
                        hits.push((cr, Hit::Ctl(i, 0)));
                    }
                    Ctl::Zones(fracs) => {
                        let pv = RectF::new(cr.x, r.y + (r.h - 44.0) / 2.0, 104.0, 44.0);
                        p.fill_round_rect(pv, 4.0, field);
                        for f in fracs {
                            let z = RectF::new(pv.x + 3.0 + f.0 * (pv.w - 6.0), pv.y + 3.0 + f.1 * (pv.h - 6.0), f.2 * (pv.w - 6.0), f.3 * (pv.h - 6.0)).inset(1.5, 1.5);
                            p.fill_round_rect(z, 2.0, theme.accent.with_alpha(0.55));
                        }
                        let mut x = pv.x + pv.w + 10.0;
                        for (k, label) in ["Previous", "Next", "Edit zones"].iter().enumerate() {
                            let bw = p.measure(label, 13.0, 400) + 24.0;
                            let br = RectF::new(x, cr.y, bw, cr.h);
                            x += bw + 6.0;
                            p.fill_round_rect(br, 5.0, if hov(k as i32) { theme.hover } else { field });
                            p.text(label, br, 13.0, 400, true, theme.text);
                            hits.push((br, Hit::Ctl(i, k as i32)));
                        }
                    }
                }
            }
            content_h = y + scroll + 20.0;
            p.pop_clip();
            bar.set(RectF::new(w - 14.0, 4.0, 14.0, h - 8.0), scroll, h, content_h);
            bar.draw(p, &theme);
        });
        self.bar = bar;
        self.content_h = content_h;
        self.hits = hits;
        ok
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

/// A choice with more options than this is a button that opens a list.
const MAX_INLINE: usize = 12;
/// The part of a control that is that button.
const PICK: i32 = -1;

/// Shows the options of a long choice. Returns the picked one's index.
fn pick_option(options: &[(String, String)], cur: &str, theme: Theme) -> Option<i32> {
    let items = options
        .iter()
        .enumerate()
        .map(|(i, (v, l))| crate::popup::Item::new(i + 1, l).checked(v == cur))
        .collect();
    let i = crate::popup::show(items, theme)?.checked_sub(1)?;
    (i < options.len()).then_some(i as i32)
}

fn control_width(p: &Painter, ctl: &Ctl) -> f32 {
    match ctl {
        Ctl::Header | Ctl::Note => 0.0,
        Ctl::Toggle(_) => 96.0,
        Ctl::Choice(options, _) if options.len() > MAX_INLINE => 130.0,
        Ctl::Choice(options, _) => {
            options
                .iter()
                .map(|(_, l)| p.measure(l, 13.0, 400) + 28.0)
                .sum::<f32>()
                - 4.0
        }
        Ctl::Number { .. } => 150.0,
        Ctl::Hotkey(_) => 210.0,
        Ctl::Buttons(labels) => {
            labels
                .iter()
                .map(|l| p.measure(l, 13.0, 400) + 34.0)
                .sum::<f32>()
                - 6.0
        }
        Ctl::Edit(_) => 260.0,
        Ctl::Zones(..) => {
            114.0
                + ["Previous", "Next", "Edit zones"]
                    .iter()
                    .map(|l| p.measure(l, 13.0, 400) + 30.0)
                    .sum::<f32>()
        }
    }
}

// ---------- Actions ----------

/// Shows a file or folder picker; returns the chosen path.
pub fn pick(owner: HWND, folder: bool) -> Option<String> {
    pick_with(owner, folder, &[])
}

fn pick_picture(owner: HWND) -> Option<String> {
    const PICTURES: [(&str, &str); 2] = [
        (
            "Pictures",
            "*.jpg;*.jpeg;*.jfif;*.png;*.bmp;*.dib;*.gif;*.tif;*.tiff;*.webp;*.heic;*.avif;*.jxl",
        ),
        ("All files", "*.*"),
    ];
    pick_with(owner, false, &PICTURES)
}

/// `types`: the kinds of files to choose from, as (name, patterns).
fn pick_with(owner: HWND, folder: bool, types: &[(&str, &str)]) -> Option<String> {
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_NODEREFERENCELINKS,
        FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut o = dlg.GetOptions().ok()? | FOS_FORCEFILESYSTEM | FOS_NODEREFERENCELINKS;
        if folder {
            o |= FOS_PICKFOLDERS;
        }
        dlg.SetOptions(o).ok()?;
        let (_keep, specs) = file_types(types);
        if !specs.is_empty() {
            dlg.SetFileTypes(&specs).ok()?;
        }
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

const ZIP_FILTER: [(&str, &str); 1] = [("Beckon settings", "*.zip")];

/// File types for a file dialog. The texts must outlive the specs.
fn file_types(
    types: &[(&str, &str)],
) -> (
    Vec<windows::core::HSTRING>,
    Vec<windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC>,
) {
    let strings: Vec<windows::core::HSTRING> = types
        .iter()
        .flat_map(|(n, p)| [util::wide(n), util::wide(p)])
        .collect();
    let specs = strings
        .chunks(2)
        .map(|c| windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC {
            pszName: util::pcwstr(&c[0]),
            pszSpec: util::pcwstr(&c[1]),
        })
        .collect();
    (strings, specs)
}

/// Asks where to save beckon-settings.zip.
fn save_zip(owner: HWND) -> Option<std::path::PathBuf> {
    save_as(owner, &ZIP_FILTER, "zip", "beckon-settings.zip")
}

/// Asks where to save a file: its types, their ending and the name offered.
pub fn save_as(
    owner: HWND,
    types: &[(&str, &str)],
    ending: &str,
    name: &str,
) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        FileSaveDialog, IFileSaveDialog, FOS_OVERWRITEPROMPT, SIGDN_FILESYSPATH,
    };
    unsafe {
        let dlg: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let (_keep, specs) = file_types(types);
        dlg.SetFileTypes(&specs).ok()?;
        dlg.SetDefaultExtension(&util::wide(ending)).ok()?;
        dlg.SetFileName(&util::wide(name)).ok()?;
        let o = dlg.GetOptions().ok()? | FOS_OVERWRITEPROMPT;
        dlg.SetOptions(o).ok()?;
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(Into::into)
    }
}

/// Asks for a settings zip to import.
fn open_zip(owner: HWND) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let (_keep, specs) = file_types(&ZIP_FILTER);
        dlg.SetFileTypes(&specs).ok()?;
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(Into::into)
    }
}

/// Saves the name typed into the rename field.
fn commit_edit() {
    let Some((target, text)) = with_settings(|s| s.editing.take()).flatten() else {
        return;
    };
    let name = text.trim();
    if target == EditTarget::WeatherCity {
        write_value(&path(&["clock", "weather_city"]), Some(name.into()));
        return;
    }
    if target == EditTarget::CustomColor {
        if crate::theme::parse_color(name).is_some() {
            let v = if name.starts_with('#') {
                name.to_string()
            } else {
                format!("#{name}")
            };
            write_value(&path(&["theme", "custom_color"]), Some(v.into()));
        }
        return;
    }
    if name.is_empty() {
        return;
    }
    let mut pins = crate::pins::Pins::load();
    let pin = match target {
        EditTarget::Start(i) => pins.start.get_mut(i),
        EditTarget::Bar(i) => pins.bar.get_mut(i),
        EditTarget::Profile(old) => {
            crate::profiles::rename(&old, name);
            return;
        }
        EditTarget::WeatherCity | EditTarget::CustomColor => return,
    };
    if let Some(p) = pin {
        p.name = name.to_string();
        pins.save();
        crate::bar::reload_pins();
    }
}

fn click(mut hit: Hit) {
    // Clicking anywhere but the rename field saves the new name.
    let in_field = match hit {
        Hit::Ctl(i, _) => {
            with_settings(|s| matches!(s.rows.get(i).map(|r| &r.ctl), Some(Ctl::Edit(_))))
                == Some(true)
        }
        _ => false,
    };
    if !in_field && with_settings(|s| s.editing.is_some()) == Some(true) {
        let row = |s: &Settings, i: usize| s.rows.get(i).map(|r| r.act.clone());
        let was = match hit {
            Hit::Ctl(i, _) => with_settings(|s| row(s, i)).flatten(),
            _ => None,
        };
        commit_edit();
        with_settings(|s| s.rebuild());
        // The new name can move rows (profiles are sorted by name): press
        // what was clicked, wherever it is now.
        if let Hit::Ctl(i, part) = hit {
            let now = with_settings(|s| {
                if row(s, i) == was {
                    return Some(i);
                }
                s.rows.iter().position(|r| Some(&r.act) == was.as_ref())
            })
            .flatten();
            match now {
                Some(i) => hit = Hit::Ctl(i, part),
                None => {
                    paint();
                    return;
                }
            }
        }
    }
    if hit != Hit::Search {
        with_settings(|s| s.search_focus = false);
    }
    // A search result heading: open its page with the matches highlighted.
    if let Hit::Ctl(i, _) = hit {
        let jumped = with_settings(|s| {
            let Some(Act::GoTo(pi)) = s.rows.get(i).map(|r| r.act.clone()) else {
                return false;
            };
            let titles: Vec<String> = s.rows[i + 1..]
                .iter()
                .take_while(|r| !matches!(r.ctl, Ctl::Header))
                .map(|r| r.title.clone())
                .collect();
            s.set_page(PAGES[pi].0);
            s.flash = titles;
            // Scroll so the first match is in view.
            let mut y = 64.0;
            for r in &s.rows {
                if s.flash.contains(&r.title) && !matches!(r.ctl, Ctl::Header) {
                    s.scroll = (y - 120.0f32).max(0.0);
                    break;
                }
                y += Settings::row_height(r)
                    + if matches!(r.ctl, Ctl::Header) {
                        0.0
                    } else {
                        4.0
                    };
            }
            s.content_h = s.content_h.max(y + 400.0);
            s.clamp_scroll();
            true
        });
        if jumped == Some(true) {
            paint();
            return;
        }
    }
    match hit {
        Hit::Search => {
            with_settings(|s| {
                s.search_focus = true;
                s.editing = None;
                s.recording = None;
            });
        }
        Hit::Nav(i) => {
            with_settings(|s| s.set_page(PAGES[i].0));
        }
        Hit::ShowBar => {
            let on = !SHOW_BAR.with(|c| c.get());
            SHOW_BAR.with(|c| c.set(on));
            if on {
                crate::bar::reveal_all();
            }
        }
        Hit::Ctl(i, part) => {
            let Some((row, cfg, hwnd, main)) = with_settings(|s| {
                s.rows
                    .get(i)
                    .cloned()
                    .map(|r| (r, s.cfg.clone(), s.hwnd, s.main))
            })
            .flatten() else {
                return;
            };
            let part = match &row.ctl {
                Ctl::Choice(options, cur) if part == PICK => {
                    let theme = Theme::current(cfg.bar.theme, false);
                    match pick_option(options, cur, theme) {
                        Some(p) => p,
                        None => return,
                    }
                }
                _ => part,
            };
            run(&row, part, &cfg, hwnd, main);
            with_settings(|s| s.reload());
        }
    }
    paint();
}

fn run(row: &Row, part: i32, cfg: &Config, hwnd: HWND, main: HWND) {
    match (&row.act, &row.ctl) {
        (Act::Set(p), Ctl::Toggle(on)) => write_value(p, Some((!on).into())),
        (Act::Set(p), Ctl::Choice(o, _)) => {
            if let Some((v, _)) = o.get(part as usize) {
                write_value(p, Some(v.as_str().into()));
            }
        }
        (Act::SetOrRemove(p), Ctl::Choice(o, _)) => match part {
            0 => write_value(p, None),
            k => {
                if let Some((v, _)) = o.get(k as usize) {
                    write_value(p, Some(v.as_str().into()));
                }
            }
        },
        (Act::Number(p, min, max, step), Ctl::Number { value, .. }) => {
            let v = (value + step * part as i64).clamp(*min, *max);
            if v != *value {
                write_value(p, Some(v.into()));
            }
        }
        (Act::Hotkey(key), _) => {
            if part == 1 {
                set_hotkey(key, "");
                with_settings(|s| s.recording = None);
            } else {
                with_settings(|s| {
                    s.hotkey_warn = None;
                    s.recording = Some(key.clone());
                });
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
        (_, Ctl::Edit(_)) => {}
        (Act::StartPin(i), _) | (Act::BarPin(i), _) => {
            let bar = matches!(row.act, Act::BarPin(_));
            let mut pins = crate::pins::Pins::load();
            let list = if bar { &mut pins.bar } else { &mut pins.start };
            if !list.get(*i).is_some_and(|p| p.name == row.title) {
                // The pins changed since this row was drawn: acting on its
                // position would hit another pin. Show the current list.
                on_pins_changed();
                return;
            }
            let n = list.len();
            match part {
                0 if *i > 0 && *i < n => list.swap(*i, i - 1),
                1 if *i + 1 < n => list.swap(*i, i + 1),
                2 if *i < n => {
                    let target = if bar {
                        EditTarget::Bar(*i)
                    } else {
                        EditTarget::Start(*i)
                    };
                    let name = list[*i].name.clone();
                    with_settings(|s| {
                        s.editing = Some((target, crate::textbox::TextField::new(&name)))
                    });
                    unsafe {
                        let _ = SetFocus(Some(hwnd));
                    }
                    return;
                }
                3 if *i < n => {
                    list.remove(*i);
                }
                _ => return,
            }
            pins.save();
            crate::bar::reload_pins();
        }
        (Act::BarAdd, _) => {
            let mut pins = crate::pins::Pins::load();
            let changed = match part {
                0 | 1 => {
                    pick(hwnd, part == 0).is_some_and(|p| pins.add_bar(crate::pins::for_path(&p)))
                }
                _ => {
                    let g = pins.new_group();
                    let name = pins.bar[g].name.clone();
                    with_settings(|s| {
                        s.editing =
                            Some((EditTarget::Bar(g), crate::textbox::TextField::new(&name)))
                    });
                    true
                }
            };
            if changed {
                pins.save();
                crate::bar::reload_pins();
            }
        }
        (Act::GroupItem(g, k), _) => {
            let mut pins = crate::pins::Pins::load();
            if let Some(grp) = pins.bar.get_mut(*g) {
                // Only the item this row was drawn for (see above).
                let same = grp
                    .items
                    .get(*k)
                    .is_some_and(|it| it.name == row.title.trim_start());
                if !same {
                    on_pins_changed();
                } else {
                    grp.items.remove(*k);
                    pins.save();
                    crate::bar::reload_pins();
                }
            }
        }
        (Act::GroupAdd(g), _) => {
            if let Some(path) = pick(hwnd, part == 1) {
                let mut pins = crate::pins::Pins::load();
                if let Some(grp) = pins.bar.get_mut(*g) {
                    grp.items.push(crate::pins::for_path(&path));
                    pins.save();
                    crate::bar::reload_pins();
                }
            }
        }
        (Act::StartPinAdd, _) => {
            if let Some(p) = pick(hwnd, part == 1) {
                crate::pins::pin_paths_to_start(&[p]);
            }
        }
        (Act::ListItem(p, v, shown), _) => {
            let mut list = list_value(cfg, p);
            let i = list.iter().position(|x| x == v);
            match (shown, part, i) {
                (false, _, None) => list.push(v.clone()),
                (true, 0, Some(i)) if i > 0 => list.swap(i, i - 1),
                (true, 1, Some(i)) if i + 1 < list.len() => list.swap(i, i + 1),
                (true, 2, Some(i)) => {
                    list.remove(i);
                }
                _ => return,
            }
            write_value(p, Some(str_array(&list)));
        }
        (Act::Footer(v, place), _) => footer_move(cfg, v, *place, part),
        (Act::TrayPin(exe), Ctl::Toggle(on)) => {
            let mut list = cfg.tray.pinned.clone();
            let mut hidden = cfg.tray.hidden.clone();
            let lower = exe.to_lowercase();
            list.retain(|p| p.to_lowercase() != lower);
            hidden.retain(|p| p.to_lowercase() != lower);
            // Off also hides icons Windows Settings promoted.
            if *on {
                hidden.push(lower);
            } else {
                list.push(exe.clone());
            }
            save_tray_lists(&list, &hidden);
        }
        (Act::ZoneMonitor(n), _) => {
            let Some(m) = monitors::all().into_iter().find(|m| m.number == *n) else {
                return;
            };
            if part == 2 {
                let at = POINT {
                    x: (m.rect.left + m.rect.right) / 2,
                    y: (m.rect.top + m.rect.bottom) / 2,
                };
                crate::app::post_action(main, crate::app::Action::ZoneEditor, at);
                return;
            }
            let cur = zones::layout_name(&m);
            let choices = zones::choices(&m);
            let idx = choices.iter().position(|(n, _)| *n == cur);
            let len = choices.len();
            let next = match (idx, part) {
                (Some(k), 0) => (k + len - 1) % len,
                (Some(k), _) => (k + 1) % len,
                (None, _) => 0,
            };
            zones::assign(&m, &choices[next].0);
        }
        (Act::WeatherCity, _) => {
            if part == 1 {
                write_value(&path(&["clock", "weather_city"]), Some("".into()));
            } else {
                let city = cfg.clock.weather_city.clone();
                with_settings(|s| {
                    s.editing = Some((
                        EditTarget::WeatherCity,
                        crate::textbox::TextField::new(&city),
                    ))
                });
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
        (Act::PickMonitor, Ctl::Choice(o, _)) => {
            if let Some(n) = o.get(part as usize).and_then(|(v, _)| v.parse().ok()) {
                with_settings(|s| s.bar_monitor = n);
            }
        }
        (Act::MonitorMode(n), Ctl::Choice(o, _)) => {
            let key = n.to_string();
            // The old `monitors` table would keep overriding "Same as above".
            write_value(&path(&["bar", "monitors", &key]), None);
            let p = path(&["bar", "layouts", &key, "mode"]);
            match o.get(part as usize) {
                Some((v, _)) if part > 0 => write_value(&p, Some(v.as_str().into())),
                _ => write_value(&p, None),
            }
        }
        (Act::BoolOrRemove(p), _) => match part {
            1 => write_value(p, Some(true.into())),
            2 => write_value(p, Some(false.into())),
            _ => write_value(p, None),
        },
        (Act::CustomColor, _) => {
            if part == 1 {
                write_value(&path(&["theme", "custom_color"]), Some("#4CC2FF".into()));
            } else {
                let color = cfg.theme.custom_color.clone();
                with_settings(|s| {
                    s.editing = Some((
                        EditTarget::CustomColor,
                        crate::textbox::TextField::new(&color),
                    ))
                });
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
        (Act::ProfileSave, _) => {
            crate::profiles::save_current(None);
        }
        (Act::Profile(name), _) => match part {
            0 => crate::profiles::apply(name),
            1 => {
                crate::profiles::save_current(Some(name));
            }
            2 => {
                with_settings(|s| {
                    s.editing = Some((
                        EditTarget::Profile(name.clone()),
                        crate::textbox::TextField::new(name),
                    ))
                });
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
            3 => crate::profiles::delete(name),
            _ => {}
        },
        (Act::RuleRemove(usize::MAX), _) => {
            let p = crate::paths::config_dir().join("app_rules.toml");
            if !p.exists() {
                crate::apprules::save(Vec::new());
            }
            crate::apps::open(&p.display().to_string());
        }
        (Act::RuleRemove(i), _) => crate::apprules::remove(*i),
        (Act::Picture(monitor), _) => {
            let at = path(&["desktop", "pictures", monitor]);
            if part == 1 {
                write_value(&at, None);
            } else if let Some(p) = pick_picture(hwnd) {
                write_value(&at, Some(p.into()));
            }
        }
        (Act::QuietRemove(exe), _) => set_quiet_app(exe, false),
        (Act::QuietAdd, _) => {
            let picked = if part == 0 {
                pick_running_app(cfg, &cfg.general.quiet_apps)
            } else {
                pick(hwnd, false)
            };
            if let Some(p) = picked {
                let k = crate::quiet::key(&p);
                if crate::quiet::allowed(&k) {
                    set_quiet_app(&k, true);
                } else {
                    crate::install::show_message(&format!(
                        "{k} is part of Windows or Beckon, so it can't be quieted."
                    ));
                }
            }
        }
        (Act::StartupApp(app), Ctl::Toggle(on)) => {
            let turn_on = !on;
            let mut off = cfg.startup.off.clone();
            off.retain(|o| o.trim().to_lowercase() != *app);
            if !turn_on {
                off.push(app.clone());
            }
            tracing::info!(app = %app, on = turn_on, "startup app switched");
            let left = crate::startup::set_in_windows(app, turn_on);
            if off != cfg.startup.off {
                write_value(&path(&["startup", "off"]), Some(str_array(&off)));
            }
            STARTUP_LIST.with(|l| l.borrow_mut().take());
            if let Some(text) = left {
                crate::install::show_message(text);
            }
        }
        (Act::StartupAdd, _) => {
            let picked = if part == 0 {
                let mut listed: Vec<String> =
                    startup_programs().into_iter().map(|p| p.name).collect();
                listed.extend(cfg.startup.apps.keys().cloned());
                listed.extend(crate::startwin::last_sign_in().into_iter().map(|s| s.exe));
                pick_running_app(cfg, &listed)
            } else {
                pick(hwnd, false)
            };
            if let Some(p) = picked {
                let k = crate::quiet::key(&p);
                if crate::quiet::allowed(&k) {
                    let listed = cfg.startup.apps.keys().any(|a| crate::quiet::key(a) == k);
                    if !listed {
                        write_value(&path(&["startup", "apps", &k]), Some("minimized".into()));
                    }
                } else {
                    crate::install::show_message(&format!(
                        "{k} is part of Windows or Beckon, so its window can't be changed."
                    ));
                }
            }
        }
        (Act::NotifyAccess, Ctl::Buttons(labels)) => {
            match labels.get(part as usize).map(String::as_str) {
                Some("Allow access") | Some("Ask again") => crate::notify::request_access(main),
                _ => crate::apps::open("ms-settings:privacy-notifications"),
            }
        }
        (Act::About(AboutAct::Folders), _) => match part {
            0 => crate::apps::open(&crate::paths::config_file().to_string_lossy()),
            1 => crate::apps::open(&crate::paths::config_dir().to_string_lossy()),
            _ => crate::apps::open(&crate::paths::log_dir().to_string_lossy()),
        },
        (Act::About(AboutAct::Install), _) => crate::install::spawn_installer(),
        (Act::About(AboutAct::Problem), _) => crate::report::window::open(),
        (Act::About(AboutAct::Report), _) => {
            crate::stats::log_memory();
            crate::textbox::set_clipboard(&crate::stats::report());
        }
        (Act::About(AboutAct::Update), Ctl::Buttons(labels)) => {
            match (
                labels.get(part as usize).map(String::as_str),
                crate::update::available(),
            ) {
                (Some("Update"), Some(u)) => crate::update::install(u),
                (Some("What's new"), Some(u)) => crate::apps::open(&u.url),
                _ => crate::update::check(main, true),
            }
        }
        (Act::ForgetOpened, _) => {
            crate::learn::forget();
        }
        (Act::About(AboutAct::Backup), _) => {
            let result = if part == 0 {
                save_zip(hwnd)
                    .map(|p| crate::backup::export(&p).map(|_| format!("Saved {}", p.display())))
            } else {
                open_zip(hwnd).map(|p| {
                    crate::backup::import(&p).map(|names| {
                        unsafe {
                            let _ = PostMessageW(
                                Some(main),
                                crate::app::WM_BECKON_CONFIG_CHANGED,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        crate::bar::reload_pins();
                        format!("Imported {}.", names.join(", "))
                    })
                })
            };
            match result {
                Some(Ok(text)) => tracing::info!("{text}"),
                Some(Err(e)) => crate::install::show_message(&e),
                None => {}
            }
        }
        (Act::About(AboutAct::Uninstall), _) => crate::install::spawn_uninstaller(),
        (Act::About(AboutAct::ShellAtSignIn), _) => {
            let arg = if crate::install::shell_at_sign_in() {
                "--shell-off"
            } else {
                "--shell-on"
            };
            crate::shell::spawn_self(&[arg]);
        }
        (Act::About(AboutAct::Shell), _) => {
            if crate::shell::active() {
                unsafe {
                    let _ = PostMessageW(
                        Some(main),
                        crate::shell::WM_BECKON_SHELL_EXIT,
                        WPARAM(1),
                        LPARAM(0),
                    );
                }
            } else {
                crate::shell::spawn_self(&["--shell-now"]);
            }
        }
        (Act::About(AboutAct::Pause), _) => {
            if part == 0 {
                crate::app::post_action(main, crate::app::Action::EscapeHatch, POINT::default());
            } else {
                unsafe {
                    let _ =
                        PostMessageW(Some(main), crate::app::WM_BECKON_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
        _ => {}
    }
}

/// A key pressed while recording a hotkey. Returns true if it was used.
fn record_key(vk: VIRTUAL_KEY) -> bool {
    let Some((key, cfg, hwnd)) =
        with_settings(|s| s.recording.clone().map(|k| (k, s.cfg.clone(), s.hwnd))).flatten()
    else {
        return false;
    };
    if is_modifier(vk) {
        return true;
    }
    let (ctrl, alt, shift, win) = (
        down(VK_CONTROL),
        down(VK_MENU),
        down(VK_SHIFT),
        down(VK_LWIN) || down(VK_RWIN),
    );
    let plain = !(ctrl || alt || shift || win);
    if plain && vk == VK_ESCAPE {
        with_settings(|s| s.recording = None);
        return true;
    }
    if plain && vk == VK_BACK {
        set_hotkey(&key, "");
        with_settings(|s| {
            s.recording = None;
            s.reload();
        });
        return true;
    }
    let Some(name) = key_name(vk) else {
        return true;
    };
    if plain {
        with_settings(|s| {
            s.hotkey_warn = Some((key.clone(), "Add Ctrl, Alt, Shift or Win".into()))
        });
        return true;
    }
    let mut text = String::new();
    for (on, m) in [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (win, "Win")] {
        if on {
            text.push_str(m);
            text.push('+');
        }
    }
    text.push_str(&name);
    // Is it free? Beckon's own shortcuts are registered already, so only probe new ones.
    let ours = HOTKEYS
        .iter()
        .any(|(k, _, _)| hotkey_value(&cfg, k).eq_ignore_ascii_case(&text));
    let mut warn = None;
    if ours && !hotkey_value(&cfg, &key).eq_ignore_ascii_case(&text) {
        warn = Some("Beckon already uses this shortcut".to_string());
    } else if !ours {
        if let Ok(chord) = crate::hotkey::parse(&text) {
            let mods = HOT_KEY_MODIFIERS(chord.mods) | MOD_NOREPEAT;
            unsafe {
                if RegisterHotKey(Some(hwnd), HOTKEY_PROBE_ID, mods, chord.vk).is_ok() {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_PROBE_ID);
                } else {
                    warn = Some("Another app already uses this shortcut".to_string());
                }
            }
        }
    }
    match warn {
        Some(w) => {
            with_settings(|s| s.hotkey_warn = Some((key, format!("{text}: {w}"))));
        }
        None => {
            set_hotkey(&key, &text);
            with_settings(|s| {
                s.recording = None;
                s.hotkey_warn = None;
                s.reload();
            });
        }
    }
    true
}

/// Saves a recorded hotkey: Beckon's own in config.toml, a profile's in its file.
fn set_hotkey(key: &str, text: &str) {
    match key.strip_prefix("profile:") {
        Some(name) => crate::profiles::set_hotkey(name, text),
        None => write_value(&path(&["hotkeys", key]), Some(text.into())),
    }
}

/// Opens Settings on the Profiles page.
pub fn open_profiles() {
    open(crate::app::main_hwnd());
    with_settings(|s| s.set_page(Page::Profiles));
    paint();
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
                s.clamp_scroll();
            });
            paint();
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            with_settings(|s| s.dpi = ((wparam.0 & 0xFFFF) as u32).max(96));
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
                let held = with_settings(|s| {
                    if !s.bar.press(x, y) {
                        return false;
                    }
                    s.coast.stop();
                    s.scroll = s.bar.drag(y).unwrap_or(s.scroll);
                    s.hover = None;
                    true
                });
                if held == Some(true) {
                    SetCapture(hwnd);
                    paint();
                    return LRESULT(0);
                }
                let in_search = with_settings(|s| {
                    if s.hit(x, y) != Some(Hit::Search) {
                        return false;
                    }
                    s.search_focus = true;
                    if crate::textbox::contains(&s.search, x, y) {
                        crate::textbox::mouse_down(&mut s.search, x);
                    }
                    true
                });
                if in_search == Some(true) {
                    paint();
                    return LRESULT(0);
                }
                let in_box = with_settings(|s| {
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
                if in_box == Some(true) {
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
            if with_settings(|s| {
                s.selecting = false;
                s.bar.release()
            }) == Some(true)
            {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(lparam) {
                let selected = with_settings(|s| {
                    if let Some(to) = s.bar.drag(y) {
                        s.scroll = to;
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
                if selected == Some(true) {
                    paint();
                    return LRESULT(0);
                }
                let changed = with_settings(|s| {
                    if !s.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        s.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let h = s.hit(x, y);
                    let bar = s.bar.hover(Some((x, y)));
                    std::mem::replace(&mut s.hover, h) != h || bar
                });
                if changed == Some(true) {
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
            if with_settings(|s| s.bar.release()) == Some(true) {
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
            if with_settings(|s| std::mem::take(&mut s.selecting)) == Some(true) {
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            if let Some((x, y)) = dip_point(lparam) {
                let hit = with_settings(|s| s.hit(x, y)).flatten();
                match hit {
                    Some(h) => click(h),
                    None => {
                        if with_settings(|s| s.editing.is_some()) == Some(true) {
                            commit_edit();
                            with_settings(|s| s.rebuild());
                            paint();
                        }
                        if with_settings(|s| s.recording.take().is_some()) == Some(true) {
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
                && with_settings(|s| s.recording.is_none()) == Some(true) =>
        {
            if with_settings(|s| s.editing.is_some()) == Some(true) {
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
        WM_KEYDOWN if with_settings(|s| s.search_focus) == Some(true) => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let edited = with_settings(|s| crate::textbox::key(&mut s.search, vk, true)).flatten();
            match edited {
                Some(changed) => {
                    if changed {
                        with_settings(|s| {
                            s.coast.stop();
                            s.scroll = 0.0;
                            s.rebuild();
                        });
                    }
                }
                None if vk == VK_ESCAPE => with_settings(|s| {
                    if s.search.as_str().is_empty() {
                        s.search_focus = false;
                    }
                    s.search.clear();
                    s.coast.stop();
                    s.scroll = 0.0;
                    s.rebuild();
                })
                .unwrap_or(()),
                None => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            paint();
            LRESULT(0)
        }
        WM_CHAR if with_settings(|s| s.search_focus) == Some(true) => {
            let ch = wparam.0 as u32;
            let changed = with_settings(|s| crate::textbox::char_in(&mut s.search, ch));
            if changed == Some(true) {
                with_settings(|s| {
                    s.coast.stop();
                    s.scroll = 0.0;
                    s.rebuild();
                });
            }
            paint();
            LRESULT(0)
        }
        WM_KEYDOWN if with_settings(|s| s.editing.is_some()) == Some(true) => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let edited = with_settings(|s| {
                let (_, f) = s.editing.as_mut()?;
                crate::textbox::key(f, vk, true)
            })
            .flatten();
            if let Some(changed) = edited {
                if changed {
                    with_settings(|s| s.rebuild());
                }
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
        WM_CHAR if with_settings(|s| s.editing.is_some()) == Some(true) => {
            let ch = wparam.0 as u32;
            let changed = with_settings(|s| {
                s.editing
                    .as_mut()
                    .is_some_and(|(_, f)| crate::textbox::char_in(f, ch))
            });
            if changed == Some(true) {
                with_settings(|s| s.rebuild());
            }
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
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // Typing anywhere else starts a search.
        WM_CHAR => {
            let ch = wparam.0 as u32;
            let typed = with_settings(|s| {
                if s.recording.is_some() || s.recorded_key || !starts_search(ch) {
                    return false;
                }
                s.search_focus = true;
                s.search.select_all();
                if crate::textbox::char_in(&mut s.search, ch) {
                    s.coast.stop();
                    s.scroll = 0.0;
                    s.rebuild();
                }
                true
            });
            if typed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_SYSCHAR | WM_SYSKEYUP if with_settings(|s| s.recording.is_some()) == Some(true) => {
            LRESULT(0)
        }
        WM_DESTROY => {
            crate::trail::note("Settings closes");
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
