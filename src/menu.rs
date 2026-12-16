//! The cursor menu: a panel that opens at the mouse pointer with a search box,
//! open windows, apps and commands. Fully keyboard driven.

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

use crate::app::MenuSection;
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::{apps, search, util, winlist};

const CLASS: &str = "Beckon.Menu";
const TIMER_CARET: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

const PAD: f32 = 8.0;
const SEARCH_H: f32 = 40.0;
const HEADER_H: f32 = 26.0;
const ROW_H: f32 = 36.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Settings,
    TaskManager,
    Explorer,
    ShowDesktop,
    Lock,
    EditConfig,
    Quit,
}

const COMMANDS: [(Command, &str, &str); 7] = [
    (Command::Settings, "Settings", "Windows settings"),
    (Command::TaskManager, "Task Manager", "See what is running"),
    (Command::Explorer, "File Explorer", "Browse files"),
    (
        Command::ShowDesktop,
        "Show desktop",
        "Minimize every window",
    ),
    (Command::Lock, "Lock", "Lock this PC"),
    (Command::EditConfig, "Beckon settings", "Open config.toml"),
    (
        Command::Quit,
        "Quit Beckon",
        "Bring back the Windows taskbar",
    ),
];

#[derive(Debug, Clone)]
enum Kind {
    Window(isize),
    App(apps::App),
    Command(Command),
    Note,
}

#[derive(Debug, Clone)]
struct Row {
    kind: Kind,
    title: String,
    subtitle: String,
    /// Section heading drawn above this row when it starts a group.
    header: Option<&'static str>,
}

struct Menu {
    hwnd: HWND,
    main: HWND,
    surface: Option<Surface>,
    dpi: u32,
    theme: Theme,
    width_dips: f32,
    pinned: Vec<String>,
    section: MenuSection,
    query: String,
    rows: Vec<Row>,
    selected: usize,
    hover: Option<usize>,
    row_rects: Vec<RectF>,
    tracking: bool,
    caret_on: bool,
    visible: bool,
    /// Anchor point and whether the menu grows upward from it.
    anchor: POINT,
    above: bool,
    work: RECT,
    size_px: (i32, i32),
    /// The window that was active before the menu opened (for layout actions).
    previous: HWND,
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

/// The window that was in front before the menu opened.
#[allow(dead_code)] // used by window layout actions (milestone 5)
pub fn previous_window() -> Option<HWND> {
    with_menu(|m| m.previous).filter(|h| !h.is_invalid())
}

/// Called when the app list finished loading.
pub fn on_apps_ready() {
    apps::take_ready();
    let hwnd = with_menu(|m| {
        if m.visible {
            m.rebuild_rows();
            Some(m.hwnd)
        } else {
            None
        }
    })
    .flatten();
    if hwnd.is_some() {
        layout_and_paint();
    }
}

/// Opens the menu at `at` (screen pixels), or closes it if it is already open on the same section.
pub fn toggle(section: MenuSection, at: POINT, cfg: &crate::config::Config, main: HWND) {
    if with_menu(|m| m.visible && m.section == section) == Some(true) {
        hide();
        return;
    }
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
        m.width_dips = cfg.menu.width.clamp(320, 800) as f32;
        m.pinned = cfg.menu.pinned.clone();
        m.section = section;
        m.query.clear();
        m.selected = 0;
        m.hover = None;
        m.caret_on = true;
        m.anchor = at;
        m.place_for(at);
        m.rebuild_rows();
        m.hwnd
    });
    let Some(hwnd) = hwnd else { return };
    apply_window_theme(hwnd, theme.dark);
    layout_and_paint();
    with_menu(|m| m.visible = true);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(Some(hwnd), TIMER_CARET, 530, None);
    }
    winlist::activate(hwnd);
    unsafe {
        let _ = SetFocus(Some(hwnd));
    }
}

pub fn hide() {
    // Re-read installed apps next time, to pick up installs and uninstalls.
    apps::invalidate();
    let hwnd = with_menu(|m| {
        m.visible = false;
        m.hwnd
    });
    if let Some(h) = hwnd {
        unsafe {
            let _ = KillTimer(Some(h), TIMER_CARET);
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

fn create(main: HWND) -> windows::core::Result<Menu> {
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
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        // The menu is an active window, where the Windows 11 acrylic backdrop renders reliably.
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
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        );
        Ok(Menu {
            hwnd,
            main,
            surface: None,
            dpi: 96,
            theme: Theme::current(crate::config::ThemeMode::System, true),
            width_dips: 440.0,
            pinned: Vec::new(),
            section: MenuSection::Full,
            query: String::new(),
            rows: Vec::new(),
            selected: 0,
            hover: None,
            row_rects: Vec::new(),
            tracking: false,
            caret_on: true,
            visible: false,
            anchor: POINT::default(),
            above: false,
            work: RECT::default(),
            size_px: (0, 0),
            previous: HWND::default(),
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
            let mut scored: Vec<(u32, Row)> = winlist::windows_mru()
                .into_iter()
                .filter_map(|w| {
                    let s = search::score(&q, &w.title).max(search::score(&q, &w.exe))?;
                    Some((
                        s,
                        Row {
                            kind: Kind::Window(w.hwnd.0 as isize),
                            title: w.title,
                            subtitle: w.exe,
                            header: None,
                        },
                    ))
                })
                .collect();
            if !q.is_empty() {
                scored.sort_by_key(|x| std::cmp::Reverse(x.0));
            }
            let group: Vec<Row> = scored.into_iter().take(limit).map(|(_, r)| r).collect();
            push_group(&mut rows, "Windows", group);
        }

        if show_apps {
            let all = apps::all();
            let group: Vec<Row> = if q.is_empty() {
                self.pinned
                    .iter()
                    .filter_map(|p| all.iter().find(|a| a.name.eq_ignore_ascii_case(p)))
                    .map(|a| Row {
                        kind: Kind::App(a.clone()),
                        title: a.name.clone(),
                        subtitle: "Pinned".into(),
                        header: None,
                    })
                    .collect()
            } else {
                let mut scored: Vec<(u32, &apps::App)> = all
                    .iter()
                    .filter_map(|a| search::score(&q, &a.name).map(|s| (s, a)))
                    .collect();
                scored.sort_by_key(|x| std::cmp::Reverse(x.0));
                scored
                    .into_iter()
                    .take(8)
                    .map(|(_, a)| Row {
                        kind: Kind::App(a.clone()),
                        title: a.name.clone(),
                        subtitle: "App".into(),
                        header: None,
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
                    }],
                );
            }
        }

        if show_commands {
            let mut scored: Vec<(u32, Row)> = COMMANDS
                .iter()
                .filter_map(|(c, title, sub)| {
                    let s = search::score(&q, title)?;
                    Some((
                        s,
                        Row {
                            kind: Kind::Command(*c),
                            title: (*title).into(),
                            subtitle: (*sub).into(),
                            header: None,
                        },
                    ))
                })
                .collect();
            if !q.is_empty() {
                scored.sort_by_key(|x| std::cmp::Reverse(x.0));
            }
            let limit = if q.is_empty() { COMMANDS.len() } else { 4 };
            push_group(
                &mut rows,
                "Commands",
                scored.into_iter().take(limit).map(|(_, r)| r).collect(),
            );
        }

        match self.section {
            MenuSection::QuickSettings => push_group(
                &mut rows,
                "Quick settings",
                vec![Row {
                    kind: Kind::Note,
                    title: "Volume, brightness and more arrive in the next update".into(),
                    subtitle: String::new(),
                    header: None,
                }],
            ),
            MenuSection::Layout => push_group(
                &mut rows,
                "Layout",
                vec![Row {
                    kind: Kind::Note,
                    title: "Window snapping and zones arrive in a later update".into(),
                    subtitle: String::new(),
                    header: None,
                }],
            ),
            _ => {}
        }

        if rows.is_empty() {
            rows.push(Row {
                kind: Kind::Note,
                title: "No matches".into(),
                subtitle: String::new(),
                header: None,
            });
        }
        self.rows = rows;
        self.selected = self.first_selectable_from(0, 1);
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
    }

    fn content_height(&self) -> f32 {
        let headers = self.rows.iter().filter(|r| r.header.is_some()).count() as f32;
        PAD + SEARCH_H + PAD + headers * HEADER_H + self.rows.len() as f32 * ROW_H + PAD
    }

    /// Sizes and positions the window for the current rows. Returns true if the size changed.
    fn layout(&mut self) -> bool {
        let s = self.scale();
        let w = (self.width_dips * s).round() as i32;
        let max_h = ((self.work.bottom - self.work.top) as f32 * 0.85) as i32;
        let h = ((self.content_height() * s).round() as i32).min(max_h);
        let gap = (12.0 * s) as i32;
        let mut x = self.anchor.x - w / 2;
        let mut y = if self.above {
            self.anchor.y - gap - h
        } else {
            self.anchor.y + gap
        };
        x = x.clamp(
            self.work.left + gap,
            (self.work.right - gap - w).max(self.work.left),
        );
        y = y.clamp(
            self.work.top + gap,
            (self.work.bottom - gap - h).max(self.work.top),
        );
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
        let changed = self.size_px != (w, h);
        self.size_px = (w, h);
        changed
    }

    fn render(&mut self) -> bool {
        let (wp, hp) = self.size_px;
        if self.surface.is_none() {
            match Surface::new(self.hwnd, wp as u32, hp as u32) {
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
        let (selected, hover, caret_on, section) =
            (self.selected, self.hover, self.caret_on, self.section);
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
                    MenuSection::Apps => "Search apps and commands",
                    _ => "Search windows, apps and commands",
                };
                p.text(hint, text_r, 14.0, 400, false, theme.text_dim);
                if caret_on {
                    p.fill_round_rect(
                        RectF::new(text_r.x, sb.y + 11.0, 1.5, sb.h - 22.0),
                        0.0,
                        theme.text,
                    );
                }
            } else {
                p.text(query, text_r, 14.0, 400, false, theme.text);
                if caret_on {
                    let cx =
                        (text_r.x + p.measure(query, 14.0, 400) + 1.0).min(text_r.x + text_r.w);
                    p.fill_round_rect(
                        RectF::new(cx, sb.y + 11.0, 1.5, sb.h - 22.0),
                        0.0,
                        theme.text,
                    );
                }
            }

            let mut y = PAD + SEARCH_H + PAD;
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
                let r = RectF::new(PAD, y, w - 2.0 * PAD, ROW_H);
                rects.push(r);
                y += ROW_H;
                if y > h {
                    continue;
                }
                let is_note = matches!(row.kind, Kind::Note);
                if !is_note && i == selected {
                    p.fill_round_rect(r, 6.0, theme.hover);
                    p.fill_round_rect(
                        RectF::new(r.x, r.y + 10.0, 3.0, r.h - 20.0),
                        1.5,
                        theme.accent,
                    );
                } else if !is_note && hover == Some(i) {
                    p.fill_round_rect(r, 6.0, theme.pressed);
                }
                let icon = 20.0;
                let ix = r.x + 12.0;
                let iy = r.y + (r.h - icon) / 2.0;
                let bmp = match &row.kind {
                    Kind::Window(hw) => crate::icons::for_window(util::isize_to_hwnd(*hw)),
                    Kind::App(a) => crate::icons::for_app(&a.id),
                    _ => None,
                };
                match (&row.kind, bmp) {
                    (_, Some(b)) => p.bitmap(&b, RectF::new(ix, iy, icon, icon), 1.0),
                    (Kind::Command(_), None) => {
                        p.stroke_circle(ix + icon / 2.0, iy + icon / 2.0, 7.0, theme.text_dim, 1.5);
                        p.fill_circle(ix + icon / 2.0, iy + icon / 2.0, 2.5, theme.text_dim);
                    }
                    (Kind::Note, None) => {}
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
                let sub_w = if row.subtitle.is_empty() {
                    0.0
                } else {
                    (p.measure(&row.subtitle, 11.5, 400) + 8.0).min(140.0)
                };
                let title_r = RectF::new(tx, r.y, r.x + r.w - 12.0 - sub_w - tx, r.h);
                p.text(
                    &row.title,
                    title_r,
                    13.0,
                    400,
                    false,
                    if is_note { theme.text_dim } else { theme.text },
                );
                if sub_w > 0.0 {
                    let sr = RectF::new(r.x + r.w - 12.0 - sub_w, r.y, sub_w, r.h);
                    p.text(&row.subtitle, sr, 11.5, 400, false, theme.text_dim);
                }
            }
        });
        self.row_rects = rects;
        ok
    }

    fn hit_row(&self, x: f32, y: f32) -> Option<usize> {
        self.row_rects
            .iter()
            .position(|r| r.contains(x, y))
            .filter(|i| self.selectable(*i))
    }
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
    if matches!(row.kind, Kind::Note) {
        return;
    }
    hide();
    match row.kind {
        Kind::Window(h) => winlist::activate(util::isize_to_hwnd(h)),
        Kind::App(a) => apps::launch(&a),
        Kind::Command(c) => run_command(c, main),
        Kind::Note => {}
    }
}

fn run_command(c: Command, main: HWND) {
    match c {
        Command::Settings => apps::open("ms-settings:"),
        Command::TaskManager => apps::open("taskmgr.exe"),
        Command::Explorer => apps::open("explorer.exe"),
        Command::ShowDesktop => {
            // The classic "minimize all" command of the (hidden) Explorer taskbar.
            if let Some(tray) = crate::taskbar::taskbar_windows().first() {
                unsafe {
                    let _ = PostMessageW(Some(*tray), WM_COMMAND, WPARAM(419), LPARAM(0));
                }
            }
        }
        Command::Lock => unsafe {
            let _ = windows::Win32::System::Shutdown::LockWorkStation();
        },
        Command::EditConfig => apps::open(&crate::paths::config_file().to_string_lossy()),
        Command::Quit => unsafe {
            let _ = PostMessageW(Some(main), crate::app::WM_BECKON_QUIT, WPARAM(0), LPARAM(0));
        },
    }
}

fn dip_point(lparam: LPARAM) -> Option<(f32, f32)> {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    with_menu(|m| {
        let s = m.scale();
        (x / s, y / s)
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            // Clicking anywhere else closes the menu.
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && is_visible() {
                hide();
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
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
                VK_RETURN => {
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
                        winlist::close(util::isize_to_hwnd(h));
                        with_menu(|m| {
                            m.rows
                                .retain(|r| !matches!(r.kind, Kind::Window(x) if x == h));
                            m.selected = m.first_selectable_from(
                                m.selected.min(m.rows.len().saturating_sub(1)),
                                1,
                            );
                        });
                        layout_and_paint();
                    }
                }
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let ch = wparam.0 as u32;
            let changed = with_menu(|m| {
                match ch {
                    0x08 => {
                        m.query.pop();
                    }
                    0x7F => {
                        // Ctrl+Backspace deletes the last word.
                        let trimmed = m.query.trim_end().len();
                        m.query.truncate(trimmed);
                        let cut = m.query.rfind(' ').map(|i| i + 1).unwrap_or(0);
                        m.query.truncate(cut);
                    }
                    c if c >= 0x20 => {
                        if let Some(c) = char::from_u32(c) {
                            m.query.push(c);
                        }
                    }
                    _ => return false,
                }
                m.caret_on = true;
                m.rebuild_rows();
                true
            });
            if changed == Some(true) {
                layout_and_paint();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CARET => {
            with_menu(|m| m.caret_on = !m.caret_on);
            paint();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some((x, y)) = dip_point(lparam) {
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
                    let h = m.hit_row(x, y);
                    std::mem::replace(&mut m.hover, h) != h
                });
                if changed == Some(true) {
                    paint();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_menu(|m| {
                m.tracking = false;
                m.hover = None;
            });
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some((x, y)) = dip_point(lparam) {
                if let Some(Some(i)) = with_menu(|m| m.hit_row(x, y)) {
                    execute(i);
                }
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            // Middle click on a window row closes that window.
            if let Some((x, y)) = dip_point(lparam) {
                let target = with_menu(|m| {
                    m.hit_row(x, y).and_then(|i| match m.rows[i].kind {
                        Kind::Window(h) => Some(h),
                        _ => None,
                    })
                })
                .flatten();
                if let Some(h) = target {
                    winlist::close(util::isize_to_hwnd(h));
                    with_menu(|m| {
                        m.rows
                            .retain(|r| !matches!(r.kind, Kind::Window(x) if x == h))
                    });
                    layout_and_paint();
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
