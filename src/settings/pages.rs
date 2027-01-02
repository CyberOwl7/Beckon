//! What is on each page of Settings.

use super::*;

/// Adds a switch for a field of the config, `c.section.key`.
macro_rules! flag {
    ($rows:ident, $c:ident.$section:ident.$key:ident, $title:expr, $desc:expr) => {
        $rows.push(toggle(
            $title,
            $desc,
            $c.$section.$key,
            &[stringify!($section), stringify!($key)],
        ))
    };
}

/// The same for a number, with its unit, limits and step.
macro_rules! amount {
    ($rows:ident, $c:ident.$section:ident.$key:ident, $title:expr, $desc:expr, $unit:expr, $range:expr, $step:expr) => {
        $rows.push(row(
            $title,
            $desc,
            Ctl::Number {
                value: $c.$section.$key as i64,
                unit: $unit,
            },
            Act::Number(
                path(&[stringify!($section), stringify!($key)]),
                $range,
                $step,
            ),
        ))
    };
}

type StartupList = Option<(std::time::Instant, Vec<crate::startup::Program>)>;

thread_local! {
    static STARTUP_LIST: RefCell<StartupList> = const { RefCell::new(None) };
}

/// The startup apps, on or off. Read again after half a minute at most: the
/// settings search asks on every key typed.
pub(super) fn startup_programs() -> Vec<crate::startup::Program> {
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

/// The list changed: read it again the next time.
pub(super) fn forget_startup_programs() {
    STARTUP_LIST.with(|l| l.borrow_mut().take());
}

/// Folds other parts of Beckon open.
pub(super) const BAR_PINS: &str = "bar pins";
pub(super) const SOUND_RULES: &str = "sound rules";
pub(super) const STARTUP: &str = "startup";

/// The bar's styles: their names in the config and here, and what they are.
pub const BAR_STYLES: [(&str, &str, &str); 4] = [
    (
        "centered",
        "Compact",
        "A small bar in the middle that grows with your windows",
    ),
    (
        "floating",
        "Floating",
        "Spans the screen, with a gap around it",
    ),
    (
        "docked",
        "Docked",
        "Full width, and windows make room for it",
    ),
    ("off", "Off", "No bar"),
];

fn how_many(n: usize) -> String {
    match n {
        0 => "None yet. Add some here".into(),
        1 => "1 so far. Add, move, rename or remove".into(),
        n => format!("{n} so far. Add, move, rename or remove"),
    }
}

impl Settings {
    pub(super) fn build_rows(&self) -> Vec<Row> {
        let q = self.search.as_str().trim().to_lowercase();
        let mut rows = if q.is_empty() {
            let mut rows = self.page_rows(self.page);
            rows.retain(|r| r.inside.is_none_or(|f| self.open_folds.contains(f)));
            rows
        } else {
            self.search_rows(&q)
        };
        if let Some((EditTarget::Number(p, ..), _)) = &self.editing {
            for r in &mut rows {
                if matches!(&r.act, Act::Number(at, ..) if at == p) {
                    r.ctl = Ctl::Edit;
                }
            }
        }
        rows
    }

    /// Every setting whose name, description, section or page matches all the
    /// words typed, grouped under its page. The controls work right here; the
    /// page heading opens the page with the matches highlighted.
    pub(super) fn search_rows(&self, q: &str) -> Vec<Row> {
        let words: Vec<&str> = q.split_whitespace().collect();
        let mut out = Vec::new();
        for (pi, (pg, label, _)) in PAGES.iter().enumerate() {
            let mut section = String::new();
            let mut hits = Vec::new();
            for mut row in self.page_rows(*pg) {
                // What is folded away is found by itself.
                row.inside = None;
                if matches!(row.ctl, Ctl::Header) {
                    section.clone_from(&row.title);
                    continue;
                }
                if matches!(row.ctl, Ctl::Note) && (row.desc.is_empty() || row.fold.is_some()) {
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
                if words.iter().all(|w| hay.contains(w) || on_button(&row, w)) {
                    hits.push(row);
                }
            }
            if !hits.is_empty() {
                out.push(row(label, "", Ctl::Header, Act::GoTo(pi)));
                out.extend(hits);
            }
        }
        if out.is_empty() {
            out.push(note("No settings match", "Try another word"));
        }
        out
    }

    /// Which of the bar's or Start's `pins` is being renamed.
    pub(super) fn renamed_pin(&self, on_bar: bool, pins: &[crate::pins::Pin]) -> Option<usize> {
        match &self.editing {
            Some((EditTarget::Pin { bar, at, was }, _)) if *bar == on_bar => {
                find_pin(pins, *at, was)
            }
            _ => None,
        }
    }

    /// The text field of `target` while it is edited, else its buttons.
    pub(super) fn edit_or(&self, target: &EditTarget, labels: &[&str]) -> Ctl {
        match &self.editing {
            Some((t, _)) if t == target => Ctl::Edit,
            _ => buttons(labels),
        }
    }

    pub(super) fn hotkey_row(&self, title: &str, desc: &str, key: &str, current: String) -> Row {
        let desc = match &self.hotkey_warn {
            Some((k, problem)) if k == key => problem,
            _ => desc,
        };
        let shown = if self.recording.as_deref() == Some(key) {
            "Press keys…".into()
        } else {
            current
        };
        row(title, desc, Ctl::Hotkey(shown), Act::Hotkey(key.into()))
    }

    pub(super) fn page_rows(&self, page: Page) -> Vec<Row> {
        let c = &self.cfg;
        let mut r = Vec::new();
        match page {
            Page::Look => {
                r.push(header("Colours"));
                r.push(choice(
                    "Theme",
                    "Black is for OLED screens: the dark theme on true black, with nothing shining through",
                    &[("system", "System"), ("dark", "Dark"), ("black", "Black"), ("light", "Light")],
                    &name_of(&c.bar.theme),
                    &["bar", "theme"],
                ));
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
                if c.theme.accent == "custom" {
                    r.push(row(
                        "Custom colour",
                        &format!(
                            "{} (hex, used when the accent is Custom)",
                            c.theme.custom_color
                        ),
                        self.edit_or(&EditTarget::CustomColor, &["Change", "Reset"]),
                        Act::CustomColor,
                    ));
                }
                if c.bar.theme != crate::config::ThemeMode::Black {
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
                    flag!(
                        r,
                        c.bar.blur,
                        "Blur behind the bar",
                        "Needs Windows transparency effects"
                    );
                }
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
                amount!(
                    r,
                    c.general.text_scale,
                    "Text size",
                    "In menus, Start and the bar. Comes on top of Windows' own text size, up to 150% in all",
                    "%",
                    80..=150,
                    5
                );
                r.push(header("Bottom of Start and the menus"));
                r.push(note(
                    "Buttons",
                    "Power, lock, settings and the rest: which ones show, and where",
                ));
                fold(&mut r, "footer", |r| {
                    footer_rows(r, &c.footer);
                });
                amount!(
                    r,
                    c.general.confirm_presses,
                    "Presses to lock, sign out, restart, shut down or quit",
                    "3 means two confirmations; presses closer than 0.3 s count once",
                    "",
                    1..=5,
                    1
                );
            }
            Page::Bar => {
                let cards = |cur: &str, act: Act| {
                    let list = BAR_STYLES.iter();
                    let list = list.map(|(v, l, t)| (v.to_string(), l.to_string(), t.to_string()));
                    row(
                        "Bar style",
                        "",
                        Ctl::Cards(list.collect(), cur.to_string()),
                        act,
                    )
                };
                let edges = [("bottom", "Bottom"), ("top", "Top")];
                r.push(header("Style"));
                let mons = monitors::all();
                let one = mons.iter().find(|m| m.number == self.bar_monitor);
                if mons.len() > 1 {
                    let mut o = vec![("0".to_string(), "All monitors".to_string())];
                    o.extend(mons.iter().map(|m| {
                        let (w, h) = (m.rect.right - m.rect.left, m.rect.bottom - m.rect.top);
                        (m.number.to_string(), format!("{} ({w}×{h})", m.number))
                    }));
                    r.push(row(
                        "Applies to",
                        "Each monitor's bar can have its own style. 1 is the leftmost",
                        Ctl::Choice(o, one.map_or(0, |m| m.number).to_string()),
                        Act::PickMonitor,
                    ));
                }
                match one.filter(|_| mons.len() > 1) {
                    None => {
                        r.push(cards(
                            &name_of(&c.bar.mode),
                            Act::Set(path(&["bar", "mode"])),
                        ));
                        r.push(choice(
                            "Screen edge",
                            "",
                            &edges,
                            &name_of(&c.bar.edge),
                            &["bar", "edge"],
                        ));
                    }
                    Some(m) => {
                        let n = m.number;
                        let key = n.to_string();
                        r.push(cards(&name_of(&c.bar.mode_for(n)), Act::MonitorMode(n)));
                        r.push(choice(
                            "Screen edge",
                            "",
                            &edges,
                            &name_of(&c.bar.edge_for(n)),
                            &["bar", "layouts", &key, "edge"],
                        ));
                        let l = c.bar.layout_for(n);
                        let main = m.rect.left == 0 && m.rect.top == 0;
                        let tray = l.tray.unwrap_or(main || c.bar.tray_on_all_monitors);
                        for (title, on, part) in [
                            ("Pins on this monitor", l.pins.unwrap_or(true), "pins"),
                            ("Tray icons on this monitor", tray, "tray"),
                            ("Clock on this monitor", l.clock.unwrap_or(true), "clock"),
                        ] {
                            r.push(toggle(title, "", on, &["bar", "layouts", &key, part]));
                        }
                        if c.bar.layouts.contains_key(&key) || c.bar.monitors.contains_key(&key) {
                            r.push(row(
                                &format!("Monitor {n} has its own style"),
                                "Goes back to what all monitors have",
                                buttons(&["Same as all"]),
                                Act::MonitorReset(n),
                            ));
                        }
                    }
                }
                amount!(r, c.bar.height, "Height", "", "px", 24..=64, 2);
                amount!(
                    r,
                    c.bar.centered_max_width_pct,
                    "Compact bar width limit",
                    "Past this share of the monitor, icons shrink and then overflow",
                    "%",
                    20..=100,
                    5
                );
                flag!(
                    r,
                    c.bar.auto_icon_size,
                    "Bar icons fit the bar",
                    "Icons grow with the bar height; turn off to pick a size below"
                );
                if !c.bar.auto_icon_size {
                    amount!(
                        r,
                        c.bar.icon_size,
                        "Bar icon size",
                        "Used when icons don't fit the bar automatically",
                        "px",
                        12..=48,
                        2
                    );
                }
                amount!(
                    r,
                    c.bar.button_width,
                    "Bar button width",
                    "0 sizes buttons to the bar height",
                    "px",
                    0..=160,
                    4
                );
                r.push(header("Hiding"));
                flag!(r, c.bar.auto_hide, "Hide when not in use",
                    "Compact and floating bars slide away; touch the screen edge to bring them back");
                flag!(
                    r,
                    c.bar.smart_hide,
                    "Only hide when a window overlaps the bar",
                    "Smart hide: stays visible over an empty desktop"
                );
                amount!(
                    r,
                    c.bar.hide_delay_ms,
                    "Hide after",
                    "How long after the pointer leaves",
                    "ms",
                    100..=5000,
                    50
                );
                flag!(r, c.bar.hide_while_typing, "Hide while typing",
                    "Typing in another app slides a compact or floating bar on that monitor away at once");
                r.push(header("Window buttons"));
                flag!(r, c.bar.group_windows, "Group windows of the same app",
                    "One button per app with a window count; a pinned app's windows show on its pin. Click steps through them, middle-click opens a new one");
                r.push(choice(
                    "Windows on each bar",
                    "",
                    &[("monitor", "This monitor's"), ("all", "All")],
                    &name_of(&c.bar.task_scope),
                    &["bar", "task_scope"],
                ));
                flag!(
                    r,
                    c.bar.all_desktops,
                    "Windows from every desktop",
                    "Off: each bar lists only the current desktop's windows"
                );
                flag!(
                    r,
                    c.bar.task_labels,
                    "Window titles on task buttons",
                    "Docked and floating bars; the compact bar is always icons only"
                );
                flag!(r, c.bar.app_badges, "Show unread badges from apps",
                    "The marker apps put on their taskbar button, like Discord's red dot or ping count");
                flag!(r, c.bar.app_progress, "Show progress on buttons",
                    "Downloads, copies and installs show their progress on the app's button: green, yellow when paused, red on error");
                flag!(
                    r,
                    c.bar.attention,
                    "Highlight windows asking for attention",
                    "An orange tint on a window that flashes for attention until you switch to it"
                );
                r.push(note(
                    "Previews",
                    "What you see when the pointer rests on a window's button",
                ));
                fold(&mut r, "previews", |r| {
                    flag!(
                        r,
                        c.bar.previews,
                        "Live previews",
                        "Hover a window's button to see it (all its windows when grouped)"
                    );
                    flag!(r, c.bar.snapshots, "Keep window snapshots for previews",
                    "Remembers a small picture of each window (in memory only) so previews of minimized windows and windows on other desktops aren't blank");
                    flag!(r, c.bar.preview_audio, "Audio controls on previews",
                    "Mute, volume and a level meter on the preview of a window whose app is playing sound (the whole app's volume)");
                    flag!(r, c.bar.peek, "Peek at windows",
                    "Rest on a preview for a second to see that window alone; the others turn to glass until you move away");
                });
                r.push(header("Items on the bar"));
                flag!(
                    r,
                    c.bar.show_date,
                    "Show the date",
                    "Docked and floating bars; the compact bar shows it on hover"
                );
                flag!(
                    r,
                    c.bar.media_player,
                    "Compact player on the bar",
                    "Cover, song and play/pause while something plays"
                );
                flag!(
                    r,
                    c.bar.volume_icon,
                    "Volume icon",
                    "Click for the volume mixer, scroll to change the volume, middle-click to mute"
                );
                flag!(
                    r,
                    c.bar.wifi_signal,
                    "Wi-Fi signal",
                    "How strong the signal is, while Wi-Fi is on. Click for the Windows settings"
                );
                flag!(r, c.bar.batteries, "Batteries",
                    "Battery levels of connected devices, and the PC's own if it has one. Red at 20% or less. Click for the Windows settings");
                flag!(r, c.bar.privacy_dot, "Microphone and camera in use",
                    "A microphone or camera icon with an orange dot while an app uses them. Click mutes the microphone");
                flag!(r, c.bar.show_desktops, "Virtual desktop button",
                    "Shows when you have two or more desktops; click to switch, scroll to step through them");
                flag!(r, c.bar.perf_widget, "Performance widget",
                    "CPU, graphics and memory use on the bar, updated every 2 seconds. Click for Task Manager");
                flag!(
                    r,
                    c.bar.perf_network,
                    "Network speed in the widget",
                    "Adds download and upload speed of your network adapters"
                );
                r.push(header("Tray icons"));
                flag!(
                    r,
                    c.tray.enabled,
                    "Show tray icons on the bar",
                    "Turn off if an app's tray icon misbehaves"
                );
                flag!(
                    r,
                    c.bar.tray_on_all_monitors,
                    "Tray icons on every bar",
                    "Off: only on the main monitor"
                );
                flag!(r, c.tray.show_all, "Show every icon",
                    "Off: only the icons below that are on, the rest behind the ^ button. You can also drag icons between the bar and the ^ pop-up");
                r.push(note(
                    "Icons to show",
                    "Which apps' icons are on the bar and which wait behind the ^ button",
                ));
                fold(&mut r, "tray icons", |r| {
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
                        r.push(note(
                            "No tray icons yet",
                            "Icons show up here while their apps run",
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
                });
                r.push(header("Pins"));
                flag!(
                    r,
                    c.bar.folder_open_on_hover,
                    "Open folder lists on hover",
                    "Off: click a folder or group on the bar to open its list"
                );
                let pins = crate::pins::Pins::load();
                let pin_ctl = |edited: bool| {
                    if edited {
                        Ctl::Edit
                    } else {
                        buttons(&["Up", "Down", "Rename", "Remove"])
                    }
                };
                r.push(note("Pins on the bar", &how_many(pins.bar.len())));
                fold(&mut r, BAR_PINS, |r| {
                    if pins.bar.is_empty() {
                        r.push(note(
                            "Nothing pinned to the bar yet",
                            "Pin a folder to get a list of its shortcuts right on the bar",
                        ));
                    }
                    let renamed = self.renamed_pin(true, &pins.bar);
                    for (i, p) in pins.bar.iter().enumerate() {
                        let desc = if p.group {
                            format!("Group of {} shortcuts", p.items.len())
                        } else {
                            p.target.clone()
                        };
                        r.push(row(
                            &p.name,
                            &desc,
                            pin_ctl(renamed == Some(i)),
                            Act::BarPin(i),
                        ));
                        if p.group {
                            for (k, item) in p.items.iter().enumerate() {
                                r.push(row(
                                    &item.name,
                                    &item.target,
                                    buttons(&["Remove"]),
                                    Act::GroupItem(i, k),
                                ));
                            }
                            r.push(row(
                                &format!("Add to {}", p.name),
                                "Or drop files on the group's icon on the bar",
                                buttons(&["Add file…", "Add folder…"]),
                                Act::GroupAdd(i),
                            ));
                        }
                    }
                    r.push(row(
                    "Add to the bar",
                    "A folder opens as a list of its shortcuts; a group is a list you fill yourself",
                    buttons(&["Add folder…", "Add file…", "New group"]),
                    Act::BarAdd,
                ));
                });
            }
            Page::Start => {
                r.push(header("Opening"));
                flag!(
                    r,
                    c.windows_shortcuts.start,
                    "Windows key opens Beckon's start menu",
                    "Off: the Windows key keeps opening Windows Start"
                );
                r.push(choice(
                    "Where Start opens",
                    "When you press the Windows key. The bar comes up there too",
                    &[
                        ("pointer_monitor", "Pointer's monitor"),
                        ("focused", "Focused window's monitor"),
                        ("pointer", "At the pointer"),
                    ],
                    &c.windows_shortcuts.start_position,
                    &["windows_shortcuts", "start_position"],
                ));
                flag!(
                    r,
                    c.start.side_by_side,
                    "Pins and apps side by side",
                    "Start is at least 900 px wide then, if the screen has room. Off: All apps is below the pins"
                );
                amount!(
                    r,
                    c.start.width,
                    "Start menu width",
                    "",
                    "px",
                    400..=1200,
                    20
                );
                amount!(
                    r,
                    c.start.height,
                    "Start menu height",
                    "",
                    "px",
                    400..=1200,
                    20
                );
                r.push(header("What it shows"));
                flag!(r, c.start.show_user, "Show your name and picture", "");
                flag!(
                    r,
                    c.start.show_media,
                    "Show what's playing",
                    "Song, cover and play/pause above the footer while music or video plays"
                );
                flag!(
                    r,
                    c.start.recent,
                    "Show what you used last",
                    "Under the pins, when those are beside the apps. Needs \"Learn from what you open\", below"
                );
                r.push(note("Sections", "Which parts Start has, and their order"));
                fold(&mut r, "start sections", |r| {
                    list_rows(
                        r,
                        &["start", "sections"],
                        &[("pinned", "Pinned"), ("all_apps", "All apps")],
                        &c.start.sections,
                    );
                });
                let pins = crate::pins::Pins::load();
                let pin_ctl = |edited: bool| {
                    if edited {
                        Ctl::Edit
                    } else {
                        buttons(&["Up", "Down", "Rename", "Remove"])
                    }
                };
                r.push(note("Pinned in Start", &how_many(pins.start.len())));
                fold(&mut r, "start pins", |r| {
                    if pins.start.is_empty() {
                        r.push(note(
                            "Nothing pinned yet",
                            "Right-click an app in the start menu and choose Pin to Start",
                        ));
                    }
                    let renamed = self.renamed_pin(false, &pins.start);
                    for (i, p) in pins.start.iter().enumerate() {
                        r.push(row(
                            &p.name,
                            &p.target,
                            pin_ctl(renamed == Some(i)),
                            Act::StartPin(i),
                        ));
                    }
                    r.push(row(
                        "Add to the start menu",
                        "Any file, folder or shortcut",
                        buttons(&["Add file…", "Add folder…"]),
                        Act::StartPinAdd,
                    ));
                });
                r.push(header("Search"));
                flag!(r, c.search.type_on_desktop, "Start typing on the desktop to search",
                    "When the desktop is in front, letters and digits open the start menu with what you type");
                flag!(
                    r,
                    c.search.files,
                    "Search files",
                    "Your folders, through the Windows Search index and Beckon's own index"
                );
                flag!(
                    r,
                    c.search.tabs,
                    "Search browser tabs",
                    "Edge, Chrome, Brave, Vivaldi, Opera and Firefox"
                );
                flag!(r, c.search.settings, "Search Settings pages", "");
                flag!(r, c.search.learn, "Learn from what you open",
                    "Apps and files you use often or used lately come first. Kept on this PC, without window titles or what you type");
                let learned = match crate::learn::count() {
                    0 => "Nothing yet".to_string(),
                    1 => "1 app, file or page so far".to_string(),
                    n => format!("{n} apps, files and pages so far"),
                };
                r.push(row(
                    "What it learned",
                    &learned,
                    buttons(&["Forget"]),
                    Act::ForgetOpened,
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
                flag!(r, c.mouse.desktop_right_click, "Right-click the desktop to open the menu",
                    "One right-click on empty desktop is enough. Shift+right-click still opens Explorer's desktop menu");
                amount!(r, c.menu.width, "Menu width", "", "px", 320..=800, 20);
                r.push(header("What it shows"));
                r.push(note(
                    "Sections",
                    "Which parts the menu has, and their order",
                ));
                fold(&mut r, "menu sections", |r| {
                    list_rows(
                        r,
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
                });
                r.push(note(
                    "Quick settings tiles",
                    "Which tiles are in quick settings, and their order",
                ));
                fold(&mut r, "quick tiles", |r| {
                    list_rows(
                        r,
                        &["menu", "quick_tiles"],
                        &[
                            ("dark_mode", "Dark mode"),
                            ("night_light", "Night light"),
                            ("wifi", "Wi-Fi"),
                            ("bluetooth", "Bluetooth"),
                            ("dnd", "Do not disturb"),
                            ("hdr", "HDR"),
                            ("profiles", "Profiles (one tile each)"),
                            ("mute", "Mute"),
                        ],
                        &c.menu.quick_tiles,
                    );
                });
                r.push(note(
                    "Pinned apps",
                    "The menu shows the bar's pins at the bottom. Change them on the bar itself, or on the Bar page",
                ));
            }
            Page::Sound => {
                flag!(r, c.windows_shortcuts.volume_osd, "Beckon volume pop-up (replaces Windows')",
                    "The volume keys change the volume in 2% steps and show Beckon's pop-up above the bar; it also shows for changes made elsewhere");
                flag!(
                    r,
                    c.mixer.all_devices,
                    "Mixer shows every output device",
                    "Off: only the default device and its apps"
                );
                flag!(r, c.mixer.quick_apps, "App volumes in quick settings",
                    "A slider for each app that made sound in the last 30 seconds. Alt+wheel over a window button changes its app's volume");
                flag!(r, c.mixer.bluetooth_battery, "Bluetooth battery levels",
                    "Reads the battery of connected Bluetooth devices, for the bar, the cursor menu and the mixer");
                r.push(header("App rules"));
                crate::apprules::reload();
                let rules = crate::apprules::rules();
                r.push(note("When an app opens its sound", "Rules start an app muted, at a set volume or on another device. Make one in the volume mixer: right-click an app, Always do this"));
                fold(&mut r, SOUND_RULES, |r| {
                    if rules.is_empty() {
                        r.push(note("No rules yet", ""));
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
                            buttons(&["Remove"]),
                            Act::RuleRemove(i),
                        ));
                    }
                    r.push(row(
                        "Rules file",
                        "app_rules.toml in Beckon's settings folder, for editing by hand",
                        buttons(&["Open"]),
                        Act::RuleRemove(usize::MAX),
                    ));
                });
            }
            Page::Notifications => {
                use crate::notify::Access;
                let access = crate::notify::access();
                r.push(header("Notifications"));
                if access == Access::NoIdentity {
                    let missing = crate::install::missing_for_notifications();
                    r.push(row(
                        "Notifications in Beckon",
                        missing.why(),
                        buttons(&[missing.what()]),
                        Act::NotifyAccess,
                    ));
                } else {
                    let (status, labels) = match access {
                        Access::Allowed => {
                            ("Beckon shows your notifications", &["Windows settings"][..])
                        }
                        Access::Denied => (
                            "Windows doesn't let Beckon read your notifications",
                            &["Ask again", "Windows settings"][..],
                        ),
                        _ => (
                            "Windows asks once if Beckon may read your notifications",
                            &["Allow access", "Windows settings"][..],
                        ),
                    };
                    r.push(row(
                        "Notifications in Beckon",
                        status,
                        buttons(labels),
                        Act::NotifyAccess,
                    ));
                }
                r.push(header("Do not disturb"));
                let times: Vec<(String, String)> = (0..48)
                    .map(|i| {
                        let t = format!("{:02}:{:02}", i / 2, (i % 2) * 30);
                        (t.clone(), t)
                    })
                    .collect();
                flag!(r, c.dnd.schedule, "On a schedule",
                    "Turns Windows' Do not disturb on and off at set times. Changing it by hand in between is kept");
                if c.dnd.schedule {
                    for (title, cur, key) in [
                        ("From", &c.dnd.start, "start"),
                        ("Until", &c.dnd.end, "end"),
                    ] {
                        r.push(row(
                            title,
                            "",
                            Ctl::Choice(times.clone(), cur.clone()),
                            Act::Set(path(&["dnd", key])),
                        ));
                    }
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
                flag!(
                    r,
                    c.dnd.fullscreen,
                    "During full-screen apps and games",
                    "Do not disturb while a full-screen app has the focus"
                );
                r.push(header("Clock panel"));
                flag!(
                    r,
                    c.clock.calendar,
                    "Calendar",
                    "A month calendar under your notifications (click the clock or the bell)"
                );
                flag!(r, c.clock.events, "Calendar events",
                    "The selected day's events from Windows' calendar. Windows asks once for access");
                r.push(row(
                    "Weather city",
                    &if c.clock.weather_city.trim().is_empty() {
                        "Not set: no weather. Type a city, e.g. Berlin or Portland, US (Open-Meteo)"
                            .to_string()
                    } else {
                        format!("{} (weather from Open-Meteo)", c.clock.weather_city)
                    },
                    self.edit_or(&EditTarget::WeatherCity, &["Change", "Clear"]),
                    Act::WeatherCity,
                ));
                flag!(
                    r,
                    c.clock.fahrenheit,
                    "Fahrenheit",
                    "Off: temperatures in °C"
                );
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
                amount!(r, c.zones.gap, "Gap between zones", "", "px", 0..=32, 2);
                flag!(r, c.zones.resize_together, "Resize neighbors together",
                    "Dragging the edge between two windows in zones resizes both. The layout stays as it is");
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
            Page::Keyboard => {
                r.push(note(
                    "Click a shortcut, then press the new keys",
                    "Esc cancels, Backspace turns a shortcut off",
                ));
                for (key, title, desc) in HOTKEYS {
                    r.push(self.hotkey_row(title, desc, key, hotkey_value(c, key)));
                }
                r.push(header("Clipboard"));
                flag!(r, c.clipboard.history, "Clipboard history",
                    "Keep the last 50 copies (in memory only, cleared when Beckon quits). Copies that apps mark as private are skipped");
                r.push(header("Alt+Tab"));
                flag!(r, c.windows_shortcuts.alt_tab, "Beckon's Alt+Tab",
                    "Live previews of every window, grouped by monitor. Arrows move, Delete closes, D switches desktops, Esc cancels. Full-screen games keep Windows' Alt+Tab");
                flag!(
                    r,
                    c.windows_shortcuts.alt_tab_all_desktops,
                    "Show windows from all desktops",
                    "Otherwise only this desktop's windows are listed at first; press D to switch"
                );
                r.push(header("Windows shortcuts"));
                r.push(note(
                    "Beckon answers these instead of Windows",
                    "Turn one off to give it back. The Windows key on its own is on the Start and search page. Win+L, Win+D, Win+E, Win+X and Win+Tab always stay with Windows",
                ));
                let w = &c.windows_shortcuts;
                for (on, title, desc, key) in [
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
            Page::Games => {
                flag!(r, c.general.hide_in_fullscreen, "Stay hidden in full-screen apps and games",
                    "The bar stays down and the menu's double-click goes to the game. The Windows key still opens Beckon");
                flag!(r, c.general.middle_click_in_games, "The menu's double-click works in games",
                    "Off: games get every right and middle click, windowed ones too (games Windows' Game Bar knows, or installed from Steam, Epic, GOG, Xbox and other stores)");
                r.push(header("Quiet background apps"));
                flag!(r, c.general.quiet_while_gaming, "Quiet these apps while gaming",
                    "While a game or other full-screen app has the focus, the apps below run in efficiency mode (like Task Manager's leaf): slower CPU, lower priority. They're back to normal 15 seconds after the game");
                flag!(r, c.general.quiet_strong, "Strong",
                    "Idle priority, exactly like Task Manager's efficiency mode. Off: Below normal priority");
                r.push(note("Apps to quiet", &how_many(c.general.quiet_apps.len())));
                fold(&mut r, "quiet apps", |r| {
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
                            buttons(&["Remove"]),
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
                    buttons(&["Running apps…", "Browse…"]),
                    Act::QuietAdd,
                ));
                });
            }
            Page::SignIn => {
                flag!(
                    r,
                    c.general.start_with_windows,
                    "Start Beckon when you sign in",
                    if crate::install::running_installed() {
                        ""
                    } else {
                        "Takes effect for the installed copy"
                    }
                );
                flag!(
                    r,
                    c.general.replace_taskbar,
                    "Replace the Windows taskbar",
                    "Off: the Windows taskbar stays and Beckon's bar sits beside it"
                );
                flag!(
                    r,
                    c.general.restart_after_crash,
                    "Restart Beckon after a crash",
                    "Up to twice in 5 minutes"
                );
                r.push(header("Beckon instead of Explorer"));
                if crate::shell::active() {
                    r.push(row(
                        "Beckon is your shell",
                        "Explorer is closed. Bring it back here or with Ctrl+Win+Alt+E",
                        buttons(&["Bring back Explorer"]),
                        Act::About(AboutAct::Shell),
                    ));
                } else {
                    r.push(row(
                        "Try Beckon as your shell",
                        "Closes Explorer until you sign out to save its memory and CPU. Ctrl+Win+Alt+E brings Explorer back",
                        buttons(&["Try now…"]),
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
                    buttons(&[if on { "Turn off…" } else { "Turn on…" }]),
                    Act::About(AboutAct::ShellAtSignIn),
                ));
                flag!(r, c.desktop.wallpaper, "Desktop wallpaper",
                    "While Beckon is your shell: shows your Windows wallpaper instead of plain black, using a second small Beckon process. Off costs nothing");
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
                            buttons(if own.is_some() {
                                &["Choose…", "Reset"]
                            } else {
                                &["Choose…"]
                            }),
                            Act::Picture(name),
                        ));
                    }
                }
                flag!(r, c.desktop.icons, "Desktop icons",
                    "While Beckon is your shell: shows the files, folders and shortcuts on your desktop, in the same second process. Shift+right-click empty space for Windows' desktop menu");
                r.push(header("Apps that start at sign-in"));
                r.push(note("Startup apps and their windows", "Which apps start, and whether their windows open, stay small or go to the tray"));
                fold(&mut r, STARTUP, |r| {
                    self.startup_rows(r);
                });
            }
            Page::Profiles => {
                r.push(note(
                    "Switch everything at once",
                    "A profile keeps the bar layout, game mode, volume, default output and input devices and app sound rules. Switch from quick settings, the Beckon button's right-click menu or a hotkey",
                ));
                r.push(row(
                    "Save the current setup as a new profile",
                    "",
                    buttons(&["Save"]),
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
                    r.push(row(
                        &p.name,
                        &p.describe(),
                        self.edit_or(
                            &EditTarget::Profile(p.name.clone()),
                            &["Switch", "Update", "Rename", "Delete"],
                        ),
                        Act::Profile(p.name.clone()),
                    ));
                    let key = format!("profile:{}", p.name);
                    r.push(self.hotkey_row("Hotkey", "Switches to this profile", &key, p.hotkey));
                }
            }
            Page::About => {
                r.push(header("Beckon"));
                let (title, desc, button) = crate::update::about();
                let mut labels = vec![button];
                if crate::update::available().is_some() {
                    labels.push("What's new");
                }
                r.push(row(
                    &title,
                    &desc,
                    buttons(&labels),
                    Act::About(AboutAct::Update),
                ));
                r.push(choice(
                    "Updates",
                    "Beckon looks for a new version once a day. Installing it waits until you're away for a few minutes, or for the next sign-in",
                    &[
                        ("auto", "Install automatically"),
                        ("tell", "Tell me"),
                        ("off", "Off"),
                    ],
                    &name_of(&c.general.updates()),
                    &["general", "updates"],
                ));
                if crate::install::running_installed() {
                    r.push(row(
                        "Installed",
                        &crate::install::install_dir().display().to_string(),
                        buttons(&["Uninstall…"]),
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
                        buttons(&["Install"]),
                        Act::About(AboutAct::Install),
                    ));
                }
                r.push(row(
                    "Pause Beckon",
                    "Brings back the Windows taskbar; the escape hatch hotkey resumes",
                    buttons(&["Pause", "Quit Beckon"]),
                    Act::About(AboutAct::Pause),
                ));
                r.push(header("Help"));
                r.push(row(
                    "Welcome",
                    "The first steps again: the bar, your taskbar pins, the menu, notifications and updates",
                    buttons(&["Show"]),
                    Act::About(AboutAct::Welcome),
                ));
                r.push(row(
                    "Report a problem",
                    "Makes one text file about Beckon and this PC for someone who can help. You read it first; Beckon doesn't send it",
                    buttons(&["Report…"]),
                    Act::About(AboutAct::Problem),
                ));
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
                    buttons(&["Copy report"]),
                    Act::About(AboutAct::Report),
                ));
                r.push(header("Files"));
                r.push(row(
                    "Settings and logs",
                    "config.toml, pins.toml and zones.toml, and the log files",
                    buttons(&["Edit config.toml", "Settings folder", "Logs folder"]),
                    Act::About(AboutAct::Folders),
                ));
                r.push(row(
                    "Back up or move your settings",
                    "Saves config, pins and zones to beckon-settings.zip; importing keeps the old files as .before-import",
                    buttons(&["Export…", "Import…"]),
                    Act::About(AboutAct::Backup),
                ));
            }
        }
        r
    }

    /// Every startup app, plus the ones with a choice or a window at the last
    /// sign-in, each with what happens to its window.
    pub(super) fn startup_rows(&self, r: &mut Vec<Row>) {
        use crate::startup::Start;
        use crate::startwin::Rule;
        let programs = startup_programs();
        r.push(note(
            "Off always wins when Beckon is your shell",
            "Apps you turn off here stay off, even if they add themselves again. Windows' own switch is set too, except for apps installed for all users",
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
            r.push(note("No startup apps found", ""));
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
        r.push(note(
            "Windows that open at sign-in",
            "What Beckon does with each app's first window in the 5 minutes after you sign in, when Beckon is your shell. Apps you open yourself are left alone",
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
            buttons(&["Running apps…", "Browse…"]),
            Act::StartupAdd,
        ));
    }
}
