//! The welcome for someone new: how the bar looks, the pins of the Windows
//! taskbar, the menu at the pointer, and notifications and updates. Each step
//! takes effect right away. Opens once by itself, and from Settings.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, MenuClick, Updates};
use crate::notify::Access;
use crate::pins::{Pin, Pins};
use crate::render::{Painter, RectF, Surface};
use crate::settings::{draw_screen, draw_switch, set_value, BAR_STYLES};
use crate::state::State;
use crate::theme::Theme;
use crate::util;

pub const CLASS: &str = "Beckon.Welcome";
const TIMER_LOOK: usize = 1;
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0);

const W: f32 = 720.0;
const H: f32 = 540.0;
const PAD: f32 = 36.0;
/// Where the part that is different in each step begins.
const TOP: f32 = 158.0;
const BUTTON_H: f32 = 34.0;
/// Taskbar pins side by side, and how many are shown.
const COLUMNS: usize = 3;
const MOST: usize = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Bar,
    Pins,
    Menu,
    Extras,
}

const STEPS: [Step; 4] = [Step::Bar, Step::Pins, Step::Menu, Step::Extras];

impl Step {
    fn title(self) -> &'static str {
        match self {
            Step::Bar => "Welcome to Beckon",
            Step::Pins => "Take your pins along?",
            Step::Menu => "A menu where your pointer is",
            Step::Extras => "Two last things",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Step::Bar => "This is your new taskbar. How should it look? It changes right away, so try them out. Everything can be changed later in Settings.",
            Step::Pins => "These are pinned to the Windows taskbar. The ones you leave on are put on Beckon's bar.",
            Step::Menu => "Your windows, apps, search and quick settings, without the way to the edge of the screen. What should open it?",
            Step::Extras => "Both can wait, and both are in Settings too.",
        }
    }
}

const CLICKS: [(MenuClick, &str, &str); 3] = [
    (
        MenuClick::Right,
        "Double right-click",
        "One right-click still opens the menu of the app under it",
    ),
    (
        MenuClick::Wheel,
        "Double click with the wheel",
        "Press the mouse wheel twice",
    ),
    (MenuClick::Off, "Only the keyboard", ""),
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Style(usize),
    Hide,
    Pin(usize),
    Click(usize),
    Notify,
    Updates,
    Skip,
    Back,
    Next,
}

struct Welcome {
    hwnd: HWND,
    main: HWND,
    surface: Option<Surface>,
    dpi: u32,
    size_px: (i32, i32),
    cfg: Config,
    steps: Vec<Step>,
    at: usize,
    /// The taskbar's shortcuts, as pins, and whether to take each along.
    found: Vec<(Pin, bool)>,
    /// How many apps were known when `found` was made.
    apps: usize,
    /// The menu was opened in its step.
    tried: bool,
    updates: bool,
    hits: Vec<(RectF, Hit)>,
    hover: Option<Hit>,
    down: Option<Hit>,
    focus: Option<Hit>,
    tracking: bool,
}

thread_local! {
    static WELCOME: RefCell<Option<Welcome>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Welcome) -> R) -> Option<R> {
    WELCOME.with(|w| w.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn is_open() -> bool {
    with(|_| ()).is_some()
}

/// The steps grow with the text, as far as most screens have room.
fn zoom() -> f32 {
    crate::render::text_scale().clamp(1.0, 1.35)
}

/// Opens it, at the step it was left at if Beckon had to start again.
pub fn open(main: HWND) {
    if let Some(h) = with(|w| w.hwnd) {
        crate::winlist::activate(h);
        return;
    }
    crate::apps::ensure_loaded(main);
    let cfg = Config::load().unwrap_or_default();
    let hwnd = match create(&cfg) {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("could not open the welcome: {e}");
            return;
        }
    };
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let mut new = Welcome::new(hwnd, main, cfg, dpi, (rc.right, rc.bottom), taskbar_pins());
    let left_at = State::load().welcome.unwrap_or(0) as usize;
    let step = STEPS.get(left_at).copied().unwrap_or(Step::Bar);
    new.at = new.steps.iter().position(|s| *s == step).unwrap_or(0);
    WELCOME.with(|w| *w.borrow_mut() = Some(new));
    crate::bar::reveal_all();
    paint();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(Some(hwnd), TIMER_LOOK, 400, None);
    }
    crate::winlist::activate(hwnd);
}

fn create(cfg: &Config) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: LoadIconW(Some(instance.into()), windows::core::PCWSTR(1 as _))
                .unwrap_or_default(),
            lpszClassName: util::pcwstr(&class),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let (_, work, dpi) = crate::monitors::at(util::pointer());
        let s = dpi as f32 / 96.0 * zoom();
        let mut r = RECT {
            right: (W * s) as i32,
            bottom: (H * s) as i32,
            ..Default::default()
        };
        let _ = AdjustWindowRectExForDpi(&mut r, STYLE, false, WINDOW_EX_STYLE(0), dpi);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW,
            util::pcwstr(&class),
            w!("Welcome to Beckon"),
            STYLE,
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let theme = Theme::current(cfg.bar.theme, false);
        crate::panel::dark_frame(hwnd, theme.dark);
        Ok(hwnd)
    }
}

/// The shortcuts on the Windows taskbar, the ones pinned first at the front.
/// Store apps aren't among them: Windows keeps those elsewhere.
fn taskbar_pins() -> Vec<Pin> {
    let dir = crate::paths::env_folder("APPDATA")
        .join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    let mut links: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.metadata().and_then(|m| m.created()).ok(), e.path()))
        .filter(|(_, p)| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")))
        .collect();
    links.sort();
    links
        .iter()
        .filter_map(|(_, p)| {
            let name = p.file_stem()?.to_string_lossy().into_owned();
            let link = crate::jumplist::shortcut(p);
            crate::apps::with(|apps| pin_for(&name, link, apps))
        })
        .collect()
}

/// The pin for a shortcut named `name` that opens `link`. Not the shortcut
/// itself: Windows deletes it once the app is unpinned there.
fn pin_for(
    name: &str,
    link: Option<crate::jumplist::Entry>,
    apps: &[crate::apps::App],
) -> Option<Pin> {
    if let Some(app) = apps.iter().find(|a| a.name.eq_ignore_ascii_case(name)) {
        return Some(crate::pins::for_app(app));
    }
    // With arguments it is more than its program, and a pin has none.
    let link = link.filter(|l| l.args.trim().is_empty())?;
    Some(Pin {
        name: name.into(),
        target: link.target,
        ..Default::default()
    })
}

impl Welcome {
    fn new(
        hwnd: HWND,
        main: HWND,
        cfg: Config,
        dpi: u32,
        size_px: (i32, i32),
        found: Vec<Pin>,
    ) -> Welcome {
        let pins = Pins::load();
        let found: Vec<(Pin, bool)> = found
            .into_iter()
            .filter(|p| !pins.is_bar_pinned(&p.target))
            .take(MOST)
            .map(|p| (p, true))
            .collect();
        let mut steps = STEPS.to_vec();
        if found.is_empty() {
            steps.retain(|s| *s != Step::Pins);
        }
        Welcome {
            hwnd,
            main,
            surface: None,
            dpi,
            size_px,
            updates: cfg.general.updates() == Updates::Auto,
            cfg,
            steps,
            at: 0,
            found,
            apps: crate::apps::with(|a| a.len()),
            tried: false,
            hits: Vec::new(),
            hover: None,
            down: None,
            focus: None,
            tracking: false,
        }
    }

    fn step(&self) -> Step {
        self.steps[self.at]
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0 * zoom()
    }

    fn go(&mut self, to: usize) {
        self.at = to;
        self.hover = None;
        self.down = None;
        self.focus = None;
        let step = STEPS.iter().position(|s| *s == self.step());
        State::change(|s| s.welcome = step.map(|i| i as u32));
    }

    /// Everything Tab stops at, from the top to the button for the next step.
    fn stops(&self) -> Vec<Hit> {
        self.hits.iter().map(|(_, h)| *h).collect()
    }

    fn render(&mut self) -> bool {
        if let Err(e) = match self.surface.as_mut() {
            Some(s) => s.resize(self.size_px.0 as u32, self.size_px.1 as u32),
            None => Surface::new(self.hwnd, self.size_px.0 as u32, self.size_px.1 as u32)
                .map(|s| self.surface = Some(s)),
        } {
            tracing::error!("welcome surface failed: {e}");
            return true;
        }
        let Some(surface) = self.surface.take() else {
            return true;
        };
        let ok = surface.draw(96.0 * self.scale(), |p| self.draw(p));
        self.surface = Some(surface);
        ok
    }

    /// Text is `zoom` times as large as the rest is, and the window is too.
    fn draw(&mut self, p: &Painter) {
        let theme = Theme::current(self.cfg.bar.theme, false);
        self.hits.clear();
        let bg = theme.surface((0x202020, 1.0), (0xF3F3F3, 1.0));
        p.fill_round_rect(RectF::new(0.0, 0.0, W, H), 0.0, bg);
        let step = self.step();
        let text = Text { p, theme: &theme };
        // How far along.
        for i in 0..self.steps.len() {
            let r = RectF::new(PAD + 30.0 * i as f32, 30.0, 24.0, 4.0);
            let c = if i <= self.at {
                theme.accent
            } else {
                theme.text_dim.fade(0.35)
            };
            p.fill_round_rect(r, 2.0, c);
        }
        text.line(
            step.title(),
            RectF::new(PAD, 46.0, W - 2.0 * PAD, 40.0),
            24.0,
            600,
            false,
        );
        text.dim(
            step.text(),
            RectF::new(PAD, 88.0, W - 2.0 * PAD, 20.0),
            13.5,
            3,
        );
        match step {
            Step::Bar => self.draw_bar_step(&text),
            Step::Pins => self.draw_pins(&text),
            Step::Menu => self.draw_menu_step(&text),
            Step::Extras => self.draw_extras(&text),
        }
        // The way on.
        let y = H - 24.0 - BUTTON_H;
        let last = self.at + 1 == self.steps.len();
        if !last {
            self.button(
                &text,
                "Skip all",
                RectF::new(PAD, y, 90.0, BUTTON_H),
                Hit::Skip,
            );
        }
        let mut x = W - PAD - 110.0;
        let next = RectF::new(x, y, 110.0, BUTTON_H);
        if self.at > 0 {
            x -= 98.0;
            self.button(&text, "Back", RectF::new(x, y, 90.0, BUTTON_H), Hit::Back);
        }
        let label = match step {
            _ if last => "Done".to_string(),
            Step::Pins => match self.found.iter().filter(|f| f.1).count() {
                0 => "Next".into(),
                n => format!("Pin {n}"),
            },
            _ => "Next".into(),
        };
        self.button(&text, &label, next, Hit::Next);
        if let Some(f) = self.focus {
            if let Some((r, _)) = self.hits.iter().find(|(_, h)| *h == f) {
                p.stroke_round_rect(r.inset(-3.0, -3.0), 8.0, theme.text, 2.0);
            }
        }
    }

    fn button(&mut self, t: &Text, label: &str, r: RectF, hit: Hit) {
        let main = hit == Hit::Next;
        let c = match (main, self.hover == Some(hit)) {
            (true, false) => t.theme.accent,
            (true, true) => t.theme.accent.fade(0.85),
            (_, over) => t.theme.text.fade(if over { 0.14 } else { 0.08 }),
        };
        t.p.fill_round_rect(r, 5.0, c);
        let ink = if main {
            t.theme.on_accent
        } else {
            t.theme.text
        };
        t.p.text(
            label,
            r,
            size(13.5),
            if main { 600 } else { 400 },
            true,
            ink,
        );
        self.hits.push((r, hit));
    }

    /// The back of something to choose.
    fn card(&mut self, t: &Text, r: RectF, on: bool, hit: Hit) {
        let over = self.hover == Some(hit);
        let c = t.theme.text.fade(if over { 0.11 } else { 0.06 });
        t.p.fill_round_rect(r, 8.0, c);
        if on {
            t.p.stroke_round_rect(r, 8.0, t.theme.accent, 2.0);
        }
        self.hits.push((r, hit));
    }

    /// A row with a switch.
    fn switch(&mut self, t: &Text, r: RectF, (title, desc): (&str, &str), on: bool, hit: Hit) {
        self.card(t, r, false, hit);
        t.two_lines(title, desc, r, 76.0);
        let at = RectF::new(r.x + r.w - 62.0, r.y + r.h / 2.0 - 10.0, 44.0, 20.0);
        draw_switch(t.p, at, on, self.hover == Some(hit), t.theme);
    }

    fn draw_bar_step(&mut self, t: &Text) {
        let cur = crate::settings::name_of(&self.cfg.bar.mode);
        let gap = 14.0;
        let w = (W - 2.0 * PAD - 2.0 * gap) / 3.0;
        for (i, (mode, label, text)) in BAR_STYLES.iter().take(3).enumerate() {
            let r = RectF::new(PAD + i as f32 * (w + gap), TOP, w, 196.0);
            self.card(t, r, *mode == cur, Hit::Style(i));
            let screen = RectF::new(r.x + 14.0, r.y + 14.0, r.w - 28.0, 92.0);
            draw_screen(t.p, screen, mode, false, t.theme);
            let at = RectF::new(r.x + 14.0, r.y + 112.0, r.w - 28.0, 24.0);
            t.line(label, at, 14.0, 600, false);
            let at = RectF::new(r.x + 14.0, r.y + 137.0, r.w - 24.0, 17.0);
            t.dim(text, at, 12.0, 3);
        }
        if cur != "docked" && cur != "off" {
            let r = RectF::new(PAD, TOP + 210.0, W - 2.0 * PAD, 60.0);
            let text = "It slides away. Touch the bottom edge of the screen to bring it back";
            let words = ("Hide the bar when I don't use it", text);
            self.switch(t, r, words, self.cfg.bar.auto_hide, Hit::Hide);
        }
    }

    fn draw_pins(&mut self, t: &Text) {
        let gap = 8.0;
        let w = (W - 2.0 * PAD - gap * (COLUMNS - 1) as f32) / COLUMNS as f32;
        let found = std::mem::take(&mut self.found);
        for (i, (pin, on)) in found.iter().enumerate() {
            let (x, y) = ((i % COLUMNS) as f32, (i / COLUMNS) as f32);
            let r = RectF::new(PAD + x * (w + gap), TOP - 14.0 + y * 48.0, w, 42.0);
            self.card(t, r, false, Hit::Pin(i));
            let b = RectF::new(r.x + 12.0, r.y + 12.0, 18.0, 18.0);
            if *on {
                t.p.fill_round_rect(b, 4.0, t.theme.accent);
                t.p.glyph('\u{E73E}', b, 11.0, t.theme.on_accent);
            } else {
                t.p.stroke_round_rect(b, 4.0, t.theme.text_dim, 1.0);
            }
            let icon = RectF::new(r.x + 40.0, r.y + 11.0, 20.0, 20.0);
            let px = (20.0 * self.scale()) as u32;
            if let Some(b) = crate::icons::for_shortcut(&pin.target, px) {
                t.p.bitmap(&b, icon, if *on { 1.0 } else { 0.5 });
            }
            let at = RectF::new(r.x + 70.0, r.y, r.w - 78.0, r.h);
            t.line(&pin.name, at, 13.0, 400, false);
        }
        self.found = found;
    }

    fn draw_menu_step(&mut self, t: &Text) {
        let cur = self.cfg.mouse.menu_click();
        let keys = match self.cfg.hotkeys.menu.as_str() {
            "" => "Set a shortcut for it in Settings, under Keyboard".to_string(),
            k => format!("{k} opens it, with the other two as well"),
        };
        for (i, (click, label, text)) in CLICKS.iter().enumerate() {
            let r = RectF::new(PAD, TOP + 58.0 * i as f32, W - 2.0 * PAD, 52.0);
            self.card(t, r, *click == cur, Hit::Click(i));
            let text = if text.is_empty() { &keys } else { *text };
            t.two_lines(label, text, r, 20.0);
        }
        let r = RectF::new(PAD, TOP + 186.0, W - 2.0 * PAD, 84.0);
        t.p.stroke_round_rect(r, 8.0, t.theme.text_dim.fade(0.5), 1.0);
        let how = match cur {
            MenuClick::Right => "double right-click here".to_string(),
            MenuClick::Wheel => "double-click here with the mouse wheel".to_string(),
            MenuClick::Off => format!("press {}", self.cfg.hotkeys.menu),
        };
        let (text, color) = match self.tried {
            true => (
                "That's it. It works the same everywhere on the screen.".to_string(),
                t.theme.accent,
            ),
            false => (format!("Try it: {how}."), t.theme.text),
        };
        t.p.text(&text, r, size(14.0), 600, true, color);
    }

    fn draw_extras(&mut self, t: &Text) {
        let r = RectF::new(PAD, TOP - 20.0, W - 2.0 * PAD, 92.0);
        t.p.fill_round_rect(r, 8.0, t.theme.text.fade(0.06));
        let (text, label) = notifications();
        let bw = label.map_or(0.0, |l| t.p.measure(l, size(13.5), 400) + 32.0);
        t.two_lines("Notifications in Beckon", text, r, bw + 28.0);
        if let Some(label) = label {
            let b = RectF::new(r.x + r.w - bw - 16.0, r.y + 29.0, bw, BUTTON_H);
            self.button(t, label, b, Hit::Notify);
        }
        let r = RectF::new(PAD, TOP + 84.0, W - 2.0 * PAD, 76.0);
        let words = (
            "Install updates automatically",
            "Beckon gets new versions from GitHub and installs them while you are away from the PC. Off: it only tells you",
        );
        self.switch(t, r, words, self.updates, Hit::Updates);
        let r = RectF::new(PAD, TOP + 180.0, W - 2.0 * PAD, 20.0);
        t.dim(
            "Right-click the Beckon button on the bar for Settings, to pause Beckon or to quit. The Windows taskbar comes back when you do.",
            r,
            13.0,
            3,
        );
    }
}

/// What is to be said about notifications, and the name of the button.
fn notifications() -> (&'static str, Option<&'static str>) {
    match crate::notify::access() {
        Access::Allowed => ("Done: the bell on the bar has them.", None),
        Access::NotAsked => (
            "The bell on the bar can show them. Windows asks once if Beckon may.",
            Some("Allow"),
        ),
        Access::Denied => (
            "Windows doesn't let Beckon read them. You can change that in its settings.",
            Some("Open settings"),
        ),
        Access::NoIdentity => {
            let missing = crate::install::missing_for_notifications();
            (missing.why(), Some(missing.what()))
        }
    }
}

/// A size in this window, which has the text size in its own scale already,
/// as far as that goes.
fn size(s: f32) -> f32 {
    s / zoom()
}

struct Text<'a> {
    p: &'a Painter<'a>,
    theme: &'a Theme,
}

impl Text<'_> {
    fn line(&self, text: &str, r: RectF, s: f32, weight: u32, center: bool) {
        self.p
            .text(text, r, size(s), weight, center, self.theme.text);
    }

    /// Dimmed, on up to `most` lines as high as `r`. Returns how many.
    fn dim(&self, text: &str, r: RectF, s: f32, most: usize) -> usize {
        let lines = crate::render::wrap(text, size(s), 400, r.w, most);
        for (i, l) in lines.iter().enumerate() {
            let at = RectF::new(r.x, r.y + r.h * i as f32, r.w + 6.0, r.h);
            self.p.text(l, at, size(s), 400, false, self.theme.text_dim);
        }
        lines.len()
    }

    /// A name with a text under it, in the middle of `r`'s height, with
    /// `right` of its width left free.
    fn two_lines(&self, title: &str, text: &str, r: RectF, right: f32) {
        let w = r.w - 18.0 - right;
        let lines = crate::render::wrap(text, size(12.0), 400, w, 3).len() as f32;
        let y = r.y + (r.h - 22.0 - lines * 17.0) / 2.0;
        self.line(title, RectF::new(r.x + 18.0, y, w, 22.0), 14.0, 400, false);
        self.dim(text, RectF::new(r.x + 18.0, y + 22.0, w, 17.0), 12.0, 3);
    }
}

fn paint() {
    if with(|w| w.render()) == Some(false) {
        crate::render::reset_gfx();
        with(|w| w.surface = None);
    }
}

fn press(hit: Hit) {
    let set = |path: &[&str], v: toml_edit::Value| {
        set_value(path, v);
        let cfg = Config::load().ok();
        with(|w| {
            if let Some(cfg) = cfg {
                w.cfg = cfg;
            }
        });
    };
    match hit {
        Hit::Style(i) => {
            if let Some((mode, ..)) = BAR_STYLES.get(i) {
                set(&["bar", "mode"], (*mode).into());
            }
        }
        Hit::Hide => {
            let on = with(|w| w.cfg.bar.auto_hide).unwrap_or(true);
            set(&["bar", "auto_hide"], (!on).into());
        }
        Hit::Click(i) => {
            with(|w| w.tried = false);
            set(&["mouse", "menu_click"], CLICKS[i].0.as_str().into());
        }
        Hit::Pin(i) => {
            with(|w| {
                if let Some(f) = w.found.get_mut(i) {
                    f.1 = !f.1;
                }
            });
        }
        Hit::Updates => {
            with(|w| w.updates = !w.updates);
        }
        Hit::Notify => match crate::notify::access() {
            Access::NotAsked => {
                if let Some(main) = with(|w| w.main) {
                    crate::notify::request_access(main);
                }
            }
            Access::NoIdentity => crate::install::missing_for_notifications().do_it(),
            _ => crate::apps::open("ms-settings:privacy-notifications"),
        },
        Hit::Back => {
            with(|w| w.go(w.at.saturating_sub(1)));
        }
        Hit::Skip => return close(),
        Hit::Next => {
            let Some((step, pins, updates, last)) = with(|w| {
                let pins = w.found.iter().filter(|f| f.1).map(|f| f.0.clone());
                let last = w.at + 1 == w.steps.len();
                (w.step(), pins.collect::<Vec<_>>(), w.updates, last)
            }) else {
                return;
            };
            if step == Step::Pins && !pins.is_empty() {
                let mut all = Pins::load();
                let mut new = 0;
                for p in pins {
                    new += usize::from(all.add_bar(p));
                }
                if new > 0 {
                    all.save();
                    crate::bar::reload_pins();
                }
                tracing::info!(new, "took pins from the Windows taskbar");
            }
            if last {
                State::change(|s| s.asked_updates = true);
                crate::settings::set_updates(if updates { "auto" } else { "tell" });
                return close();
            }
            with(|w| w.go(w.at + 1));
        }
    }
    paint();
}

fn close() {
    if let Some(h) = with(|w| w.hwnd) {
        util::post(h, WM_CLOSE, 0, 0);
    }
}

fn hit(lparam: LPARAM) -> Option<Hit> {
    with(|w| {
        let (x, y) = util::lparam_dip(lparam, w.scale());
        let mut at = w.hits.iter().filter(|(r, _)| r.contains(x, y));
        at.next_back().map(|(_, h)| *h)
    })
    .flatten()
}

/// A few times a second: what happens outside of the window shows in it.
fn look() {
    let menu = crate::menu::is_visible();
    let known = crate::apps::with(|a| a.len());
    let more = with(|w| {
        w.tried |= menu && w.step() == Step::Menu;
        std::mem::replace(&mut w.apps, known) != known
    });
    // Apps known by now give better pins than their shortcuts did.
    if more == Some(true) {
        let found = taskbar_pins();
        with(|w| {
            let off: Vec<String> = w
                .found
                .iter()
                .filter(|f| !f.1)
                .map(|f| f.0.name.clone())
                .collect();
            let (at, updates) = (w.step(), w.updates);
            let new = Welcome::new(w.hwnd, w.main, w.cfg.clone(), w.dpi, w.size_px, found);
            (w.found, w.steps, w.updates) = (new.found, new.steps, updates);
            for f in &mut w.found {
                f.1 = !off.contains(&f.0.name);
            }
            w.at = w.steps.iter().position(|s| *s == at).unwrap_or(0);
        });
    }
    paint();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            paint();
            LRESULT(0)
        }
        WM_SIZE => {
            let p = util::lparam_point(lparam);
            with(|w| w.size_px = (p.x.max(1), p.y.max(1)));
            paint();
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            with(|w| w.dpi = ((wparam.0 & 0xFFFF) as u32).max(96));
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let flags = SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, None, r.left, r.top, w, h, flags);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_LOOK => {
            look();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let h = hit(lparam);
            let changed = with(|w| {
                if !w.tracking {
                    w.tracking = util::track_leave(hwnd);
                }
                std::mem::replace(&mut w.hover, h) != h
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|w| (w.tracking, w.hover) = (false, None));
            paint();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let h = hit(lparam);
            with(|w| (w.down, w.focus) = (h, None));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let h = hit(lparam);
            let down = with(|w| w.down.take()).flatten();
            if let Some(h) = h.filter(|h| Some(*h) == down) {
                press(h);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            let back = crate::winkey::key_held(VK_SHIFT) && vk == VK_TAB;
            match vk {
                VK_TAB | VK_DOWN | VK_RIGHT | VK_UP | VK_LEFT => {
                    let back = back || matches!(vk, VK_UP | VK_LEFT);
                    with(|w| {
                        let all = w.stops();
                        let at = w.focus.and_then(|f| all.iter().position(|h| *h == f));
                        let n = all.len();
                        let to = match (at, back) {
                            (None, false) => 0,
                            (None, true) => n - 1,
                            (Some(i), false) => (i + 1) % n,
                            (Some(i), true) => (i + n - 1) % n,
                        };
                        w.focus = all.get(to).copied();
                    });
                    paint();
                }
                VK_SPACE => {
                    if let Some(h) = with(|w| w.focus).flatten() {
                        press(h);
                    }
                }
                VK_RETURN => press(with(|w| w.focus).flatten().unwrap_or(Hit::Next)),
                VK_ESCAPE => close(),
                _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Done with, and Settings can open it again. When Beckon itself
            // ends, it goes on here at the next start.
            State::change(|s| s.welcome = None);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            WELCOME.with(|w| {
                if let Ok(mut w) = w.try_borrow_mut() {
                    *w = None;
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
    use crate::jumplist::Entry;

    fn link(target: &str, args: &str) -> Option<Entry> {
        Some(Entry {
            title: String::new(),
            target: target.into(),
            args: args.into(),
        })
    }

    #[test]
    fn a_taskbar_shortcut_becomes_a_pin() {
        let explorer = crate::apps::App {
            name: "File Explorer".into(),
            target: r"shell:AppsFolder\Microsoft.Windows.Explorer".into(),
            id: Default::default(),
        };
        let apps = [explorer];
        // Its shortcut opens no file, but the app is known by name.
        let p = pin_for("File explorer", None, &apps).unwrap();
        assert_eq!(p.target, apps[0].target);
        let p = pin_for("Tool", link(r"C:\x\tool.exe", ""), &apps).unwrap();
        assert_eq!(
            (p.name.as_str(), p.target.as_str()),
            ("Tool", r"C:\x\tool.exe")
        );
        // What only works with arguments, and what opens nothing, is left out.
        assert!(pin_for("Web app", link(r"C:\x\browser.exe", "--app-id=1"), &apps).is_none());
        assert!(pin_for("Gone", None, &apps).is_none());
    }

    /// Every step, to look at.
    #[test]
    #[ignore]
    fn pictures() {
        let names = [
            "File Explorer",
            "Firefox",
            "Steam",
            "Discord",
            "Visual Studio Code",
        ];
        let pins = names.map(|n| Pin {
            name: n.into(),
            target: format!(r"C:\{n}.exe"),
            ..Default::default()
        });
        for (size, scale) in [("normal", 1.0), ("large", 1.5)] {
            crate::render::set_ui(scale, 1.0, 20.0);
            let mut cfg = Config::default();
            cfg.bar.theme = crate::config::ThemeMode::Dark;
            let none = HWND::default();
            let mut w = Welcome::new(none, none, cfg, 96, (1, 1), pins.to_vec());
            for i in 0..w.steps.len() {
                w.at = i;
                w.focus = (i == 0).then_some(Hit::Next);
                let name = format!("welcome-{i}-{size}");
                crate::render::picture::save(&name, (W, H), 0, |p| w.draw(p));
            }
        }
    }
}
