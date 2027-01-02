//! User settings in `%APPDATA%\Beckon\config.toml`, hot reloaded on save.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub hotkeys: Hotkeys,
    pub mouse: Mouse,
    pub bar: Bar,
    pub menu: Menu,
    pub zones: Zones,
    pub tray: Tray,
    pub start: Start,
    pub footer: Footer,
    pub search: Search,
    pub windows_shortcuts: WindowsShortcuts,
    pub mixer: Mixer,
    pub clipboard: ClipboardCfg,
    pub clock: ClockCfg,
    pub theme: ThemeCfg,
    pub dnd: DndCfg,
    pub startup: StartupCfg,
    pub desktop: DesktopCfg,
}

/// What the desktop shows while Beckon is the shell (Explorer draws its own).
/// With both off it is plain black and costs nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DesktopCfg {
    /// The Windows wallpaper, on every monitor.
    pub wallpaper: bool,
    /// Another picture for a monitor: Windows' name of the monitor = file.
    /// (Windows' own settings can only do that while Explorer runs.)
    pub pictures: std::collections::BTreeMap<String, String>,
    /// The icons of your desktop folder.
    pub icons: bool,
}

impl DesktopCfg {
    /// Whether anything is on (then the desktop process runs).
    pub fn any(&self) -> bool {
        self.wallpaper || self.icons
    }
}

/// Startup apps (when Beckon is the shell): which ones stay off, and what
/// happens to the windows of the others.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StartupCfg {
    /// Program file name = "normal", "minimized" or "tray" (close its first
    /// window; apps with a tray icon keep running there).
    pub apps: std::collections::BTreeMap<String, String>,
    /// Program file names Beckon never starts, whatever Windows' switch says.
    pub off: Vec<String>,
}

/// Do not disturb on a schedule and during full-screen apps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DndCfg {
    /// Turn Do not disturb on from `start` to `end` (local time, "HH:MM").
    pub schedule: bool,
    pub start: String,
    pub end: String,
    /// "every", "weekdays" or "weekends" (an overnight span counts for the day it starts).
    pub days: String,
    /// Turn it on while a full-screen app or game has the focus.
    pub fullscreen: bool,
}

impl Default for DndCfg {
    fn default() -> Self {
        DndCfg {
            schedule: false,
            start: "22:00".into(),
            end: "07:00".into(),
            days: "every".into(),
            fullscreen: false,
        }
    }
}

/// Beckon's colors and see-through look.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThemeCfg {
    /// "windows" (the Windows accent), "wallpaper" (picked from the wallpaper) or "custom".
    pub accent: String,
    /// With accent = "custom": "#RRGGBB".
    pub custom_color: String,
    /// "system" (follow Windows' transparency effects), "off", "light" or "strong".
    pub translucency: String,
}

impl Default for ThemeCfg {
    fn default() -> Self {
        ThemeCfg {
            accent: "windows".into(),
            custom_color: "#4CC2FF".into(),
            translucency: "system".into(),
        }
    }
}

/// The clock panel (clock or bell on the bar): calendar, events and weather.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClockCfg {
    /// A month calendar under the notifications.
    pub calendar: bool,
    /// The day's events from Windows' calendar (needs access, asked once).
    pub events: bool,
    /// City for the weather (Open-Meteo), e.g. "Berlin" or "Portland, US". Empty: no weather.
    pub weather_city: String,
    pub fahrenheit: bool,
}

impl Default for ClockCfg {
    fn default() -> Self {
        ClockCfg {
            calendar: true,
            events: true,
            weather_city: String::new(),
            fahrenheit: false,
        }
    }
}

/// Clipboard history (kept in memory for this session only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClipboardCfg {
    /// Remember the last 50 copies. Copies marked private are always skipped.
    pub history: bool,
}

impl Default for ClipboardCfg {
    fn default() -> Self {
        ClipboardCfg { history: true }
    }
}

/// The volume mixer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Mixer {
    /// Every output device with its apps; false shows only the default device.
    pub all_devices: bool,
    /// Volume sliders for apps in quick settings (cursor menu and Win+A).
    pub quick_apps: bool,
    /// Battery levels of Bluetooth headphones, mice and keyboards.
    pub bluetooth_battery: bool,
}

impl Default for Mixer {
    fn default() -> Self {
        Mixer {
            all_devices: true,
            quick_apps: true,
            bluetooth_battery: true,
        }
    }
}

/// Windows key shortcuts that Beckon takes over. Each one on its own switch;
/// anything not listed here (Win+L, Win+D, Win+E, Win+V, Win+X, Win+Tab) stays with Windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowsShortcuts {
    /// The Windows key on its own opens Beckon's start menu.
    pub start: bool,
    /// Win+N opens Beckon's notifications.
    pub notifications: bool,
    /// Win+A opens Beckon's quick settings.
    pub quick_settings: bool,
    /// Win+S and Win+Q open Beckon's start menu to search.
    pub search: bool,
    /// Win+1 to Win+9 open or switch to the matching bar item.
    pub numbers: bool,
    /// Win+B opens the tray icons.
    pub tray: bool,
    /// Win+T steps through the window buttons; release Win to switch.
    pub tasks: bool,
    /// Win+Alt+D opens Beckon's calendar and notifications panel.
    pub calendar: bool,
    /// Win+V opens Beckon's clipboard history instead of Windows'.
    pub clipboard: bool,
    /// Alt+Tab opens Beckon's switcher (live previews, grouped by monitor).
    pub alt_tab: bool,
    /// Beckon's Alt+Tab lists windows from every virtual desktop by default.
    pub alt_tab_all_desktops: bool,
    /// Where the Windows key opens the start menu (and brings up the bar):
    /// "pointer_monitor" (the default: the pointer's monitor, whatever has
    /// focus), "focused" (the focused window's monitor) or "pointer" (right
    /// at the pointer). Only written to config.toml when picked in Settings,
    /// so a file without it follows this default.
    pub start_position: String,
    /// The volume keys show Beckon's volume pop-up instead of Windows'.
    pub volume_osd: bool,
}

impl Default for WindowsShortcuts {
    fn default() -> Self {
        WindowsShortcuts {
            start: true,
            notifications: true,
            quick_settings: true,
            search: true,
            numbers: true,
            tray: true,
            tasks: true,
            calendar: true,
            clipboard: false,
            alt_tab: true,
            alt_tab_all_desktops: false,
            start_position: "pointer_monitor".into(),
            volume_osd: true,
        }
    }
}

/// What the start menu and cursor menu search, besides apps and windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Search {
    /// Files in your folders (Windows Search index plus Beckon's own index).
    pub files: bool,
    /// Tabs open in Edge, Chrome, Brave, Vivaldi, Opera and Firefox.
    pub tabs: bool,
    /// Windows Settings pages.
    pub settings: bool,
    /// Typing on an empty desktop opens the start menu with what you type.
    pub type_on_desktop: bool,
    /// What you use often or used lately comes first in the results.
    pub learn: bool,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            files: true,
            tabs: true,
            settings: true,
            type_on_desktop: true,
            learn: true,
        }
    }
}

/// Start menu settings. Pins themselves live in pins.toml.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Start {
    /// Sections in order: "pinned", "all_apps".
    pub sections: Vec<String>,
    /// Your picture and name at the bottom left.
    pub show_user: bool,
    /// The pins on the left and All apps on the right, where the screen has
    /// room for it. Off: one below the other.
    pub side_by_side: bool,
    /// What was used last, under the pins. Only side by side.
    pub recent: bool,
    /// What's playing, with play/pause and skip, above the footer.
    pub show_media: bool,
    /// Size in DIPs.
    pub width: u32,
    pub height: u32,
}

impl Default for Start {
    fn default() -> Self {
        Start {
            sections: words(&["pinned", "all_apps"]),
            show_user: true,
            side_by_side: true,
            recent: true,
            show_media: true,
            width: 600,
            height: 700,
        }
    }
}

/// System tray settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Tray {
    /// Host tray icons in Beckon's bar. Set to false if an app's tray icon misbehaves.
    pub enabled: bool,
    /// Programs whose icons always show on the bar, by file name, e.g. ["discord.exe"].
    /// Icons you promoted in Windows Settings show too; the rest go behind the ^ button.
    pub pinned: Vec<String>,
    /// Programs whose icons always go behind the ^ button, even if Windows
    /// Settings shows them on the taskbar. Dragging an icon onto ^ adds it here.
    pub hidden: Vec<String>,
    /// Show every icon on the bar instead of using the ^ flyout.
    pub show_all: bool,
}

impl Default for Tray {
    fn default() -> Self {
        Tray {
            enabled: true,
            pinned: Vec::new(),
            hidden: Vec::new(),
            show_all: false,
        }
    }
}

/// Zone settings. Layouts themselves live in zones.toml, written by the zone editor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Zones {
    /// Space in pixels between zones and around the screen edge.
    pub gap: u32,
    /// Dragging the edge between two windows in zones resizes both.
    pub resize_together: bool,
}

impl Default for Zones {
    fn default() -> Self {
        Zones {
            gap: 8,
            resize_together: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Menu {
    /// No longer used: the menu shows the bar's pins (pins.toml) instead. Kept so
    /// older config files still load.
    pub pinned: Vec<String>,
    /// Menu width in DIPs.
    pub width: u32,
    /// What the full menu shows, in order: "windows", "desktops", "quick", "apps", "search"
    /// (files, tabs and Settings pages while you type), "commands".
    pub sections: Vec<String>,
    /// Tiles in quick settings: wifi, bluetooth, dnd (Do not disturb),
    /// night_light, dark_mode, hdr, profiles (one each), mute.
    pub quick_tiles: Vec<String>,
}

pub(crate) fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

impl Default for Menu {
    fn default() -> Self {
        Menu {
            pinned: Vec::new(),
            width: 440,
            sections: words(&["windows", "desktops", "quick", "apps", "search", "commands"]),
            quick_tiles: words(&[
                "wifi",
                "bluetooth",
                "dnd",
                "night_light",
                "dark_mode",
                "hdr",
                "profiles",
            ]),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct General {
    /// Hide the Windows taskbar and take its place. Set to false to keep it.
    pub replace_taskbar: bool,
    /// Restart Beckon automatically after a crash (up to twice in 5 minutes).
    pub restart_after_crash: bool,
    /// Start the installed Beckon when you sign in.
    pub start_with_windows: bool,
    /// What to do about newer releases on GitHub: "auto" installs them, "tell"
    /// shows a dot, "off" doesn't look. Unset (Beckon asks once) works like
    /// "tell", or "off" if the older `check_updates` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updates: Option<Updates>,
    /// Older key, still read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_updates: Option<bool>,
    /// Presses needed for lock, sign out, restart, shut down and quit (3 = two confirmations).
    pub confirm_presses: u32,
    /// Row height in menus and lists: "compact", "normal" or "large".
    pub density: Density,
    /// Text size in percent (80 to 150).
    pub text_scale: u32,
    /// Bars slide and panels fade: "on", "windows" (follow Windows' animation
    /// effects switch) or "off".
    pub animations: Animations,
    /// Keep the bar down and leave the middle mouse button to the app while a
    /// game or other full-screen app has the focus on that monitor.
    pub hide_in_fullscreen: bool,
    /// Let the menu's double-click (right or wheel) open it even in a full-screen game.
    pub middle_click_in_games: bool,
    /// Put the apps in `quiet_apps` into efficiency mode while a game or other
    /// full-screen app has the focus.
    pub quiet_while_gaming: bool,
    /// Program file names (e.g. "steamwebhelper.exe") to quiet while gaming.
    pub quiet_apps: Vec<String>,
    /// Idle priority (like Task Manager's efficiency mode) instead of Below normal.
    pub quiet_strong: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Updates {
    Auto,
    Tell,
    Off,
}

impl General {
    pub fn updates(&self) -> Updates {
        match (self.updates, self.check_updates) {
            (Some(u), _) => u,
            (None, Some(false)) => Updates::Off,
            (None, _) => Updates::Tell,
        }
    }

    /// Nobody chose yet what to do about updates.
    pub fn updates_undecided(&self) -> bool {
        self.updates.is_none() && self.check_updates != Some(false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    Compact,
    Normal,
    Large,
}

impl Density {
    pub fn factor(self) -> f32 {
        match self {
            Density::Compact => 0.85,
            Density::Normal => 1.0,
            Density::Large => 1.2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Animations {
    On,
    Windows,
    Off,
}

/// The small icons at the bottom of the start menu and the cursor menu.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Footer {
    /// The bottom row, in order. Any of: lock, sleep, sign_out, restart,
    /// shut_down, settings, windows_settings, quit, notes, mixer, task_manager,
    /// explorer, show_desktop.
    pub items: Vec<String>,
    /// The ☰ pop-up, in order. Same names as `items`; an item may be in both.
    pub popup: Vec<String>,
}

impl Default for Footer {
    fn default() -> Self {
        Footer {
            items: words(&[
                "lock",
                "sleep",
                "sign_out",
                "restart",
                "shut_down",
                "settings",
                "quit",
            ]),
            popup: words(&[
                "notes",
                "windows_settings",
                "mixer",
                "task_manager",
                "explorer",
                "show_desktop",
                "lock",
                "settings",
                "quit",
            ]),
        }
    }
}

/// Hotkeys as text, for example "Alt+Shift+W". An empty string disables one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Hotkeys {
    pub menu: String,
    pub windows: String,
    pub quick_settings: String,
    pub apps: String,
    pub layout: String,
    /// Opens the zone editor on the monitor under the pointer.
    pub zone_editor: String,
    /// Brings the Windows taskbar back and pauses Beckon. Press again to resume.
    pub escape_hatch: String,
    /// Opens the volume mixer.
    pub mixer: String,
    /// Opens clipboard history and snippets at the pointer.
    pub clipboard: String,
    /// Opens quick notes at the pointer (none by default).
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Mouse {
    /// Which double-click opens the menu at the cursor: "right", "wheel" or "off".
    /// Unset follows the older `wheel_double_click` key (off stays off), else right.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu_click: Option<MenuClick>,
    /// Older setting, read only for configs written before `menu_click`: its
    /// `true` was the old default, so it now means the new default.
    #[serde(skip_serializing)]
    pub wheel_double_click: Option<bool>,
    /// A single right-click on empty desktop opens the menu.
    pub desktop_right_click: bool,
    /// What shows the zones while a window is dragged: "click" (the right
    /// button), "shift" (while held), "always" or "off". Unset follows the
    /// older `zone_right_click` key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_trigger: Option<ZoneTrigger>,
    /// Older setting, read only for configs written before `zone_trigger`.
    #[serde(skip_serializing)]
    pub zone_right_click: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ZoneTrigger {
    /// A right-click during the drag.
    Click,
    /// While Shift is held.
    Shift,
    /// Every time a window is dragged.
    Always,
    Off,
}

impl ZoneTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            ZoneTrigger::Click => "click",
            ZoneTrigger::Shift => "shift",
            ZoneTrigger::Always => "always",
            ZoneTrigger::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MenuClick {
    /// Double right-click anywhere.
    Right,
    /// Double-click the mouse wheel.
    Wheel,
    Off,
}

impl MenuClick {
    pub fn as_str(self) -> &'static str {
        match self {
            MenuClick::Right => "right",
            MenuClick::Wheel => "wheel",
            MenuClick::Off => "off",
        }
    }
}

impl Mouse {
    /// The double-click that opens the menu.
    pub fn menu_click(&self) -> MenuClick {
        match (self.menu_click, self.wheel_double_click) {
            (Some(c), _) => c,
            (None, Some(false)) => MenuClick::Off,
            (None, _) => MenuClick::Right,
        }
    }

    /// What shows the zones during a drag.
    pub fn zone_trigger(&self) -> ZoneTrigger {
        match (self.zone_trigger, self.zone_right_click) {
            (Some(t), _) => t,
            (None, Some(false)) => ZoneTrigger::Off,
            (None, _) => ZoneTrigger::Click,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarMode {
    /// Attached to the screen edge; windows do not cover it.
    Docked,
    /// A rounded bar hovering above windows with a gap around it.
    Floating,
    /// A compact pill in the middle of the edge, only as wide as its icons.
    Centered,
    /// No bar on this monitor.
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    System,
    Dark,
    Light,
    /// Dark, with true black behind everything (for OLED screens).
    Black,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Bar {
    pub edge: Edge,
    /// Bar height in DIPs (24 to 64).
    pub height: u32,
    /// Default mode for every monitor.
    pub mode: BarMode,
    /// Per-monitor overrides by number (1 = leftmost), e.g. { "2" = "floating" }.
    pub monitors: std::collections::BTreeMap<String, BarMode>,
    /// Per-monitor layouts by number (1 = leftmost): mode, edge and which parts show.
    pub layouts: std::collections::BTreeMap<String, MonitorLayout>,
    /// Filled in by `for_monitor`: parts this monitor's bar leaves out.
    #[serde(skip)]
    pub hide_pins: bool,
    #[serde(skip)]
    pub hide_tray: bool,
    #[serde(skip)]
    pub hide_clock: bool,
    /// Gap around a floating bar, in DIPs.
    pub floating_margin: u32,
    /// Maximum width of a floating bar in DIPs; 0 spans the monitor.
    pub floating_max_width: u32,
    /// Windows 11 acrylic blur behind the bar.
    pub blur: bool,
    pub theme: ThemeMode,
    pub show_date: bool,
    /// Which windows each bar lists: those on its own monitor, or all of them.
    pub task_scope: TaskScope,
    /// The task area is centered and stops growing at this width (DIPs). Ultrawide friendly.
    pub task_area_max_width: u32,
    /// Widest a single task button gets (DIPs).
    pub task_max_width: u32,
    /// Show window titles; false gives icon-only buttons.
    pub task_labels: bool,
    /// Show tray icons on every bar, not just the main monitor's.
    pub tray_on_all_monitors: bool,
    /// Centered and floating bars slide away when the pointer leaves them and come
    /// back when the pointer touches the screen edge.
    pub auto_hide: bool,
    /// With auto_hide: only hide while a window overlaps the bar.
    pub smart_hide: bool,
    /// How long after the pointer leaves before the bar hides, in milliseconds.
    pub hide_delay_ms: u32,
    /// Typing in another app slides a centered or floating bar on that monitor
    /// away at once, until the pointer asks for it again.
    pub hide_while_typing: bool,
    /// Widest a centered bar grows, as a percentage of the monitor width.
    pub centered_max_width_pct: u32,
    /// Folder and group pins open their list on hover instead of on click.
    pub folder_open_on_hover: bool,
    /// Icon size on the bar in DIPs (12 to 48), used when `auto_icon_size` is off.
    pub icon_size: u32,
    /// Icons grow with the bar height (about 60% of it).
    pub auto_icon_size: bool,
    /// Width of icon buttons on the bar in DIPs; 0 sizes them from the bar height.
    pub button_width: u32,
    /// Live previews when hovering task buttons.
    pub previews: bool,
    /// Keep a small picture of each window (in memory only) so previews of
    /// minimized and other-desktop windows aren't blank.
    pub snapshots: bool,
    /// Volume, mute and a level meter on previews of windows whose app plays sound.
    pub preview_audio: bool,
    /// Rest on a preview for a second to see that window alone (Windows' peek).
    pub peek: bool,
    /// Show the badges apps put on their taskbar button (Discord's unread dot
    /// or ping count) while Beckon replaces the taskbar.
    pub app_badges: bool,
    /// Progress apps report (downloads, copies) shown on their buttons.
    pub app_progress: bool,
    /// Tint windows that flash for attention until they are switched to.
    pub attention: bool,
    /// One button per app: windows of the same app share it (with a count),
    /// and a pinned app's windows show on its pin.
    pub group_windows: bool,
    /// A virtual desktop button on the bar when there are two or more desktops.
    pub show_desktops: bool,
    /// List windows from every virtual desktop, not only the current one.
    pub all_desktops: bool,
    /// A compact player (cover, song, play/pause) on the bar while something plays.
    pub media_player: bool,
    /// A volume icon next to the tray: click for the mixer, scroll for volume,
    /// middle-click to mute.
    pub volume_icon: bool,
    /// How strong the Wi-Fi signal is, while Wi-Fi is on.
    pub wifi_signal: bool,
    /// Battery levels: the PC's own and those of connected devices.
    pub batteries: bool,
    /// CPU, GPU and memory use on the bar, refreshed every 2 seconds.
    pub perf_widget: bool,
    /// Download and upload speed in the performance widget.
    pub perf_network: bool,
    /// An orange-dotted microphone/camera icon while an app uses them.
    pub privacy_dot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskScope {
    Monitor,
    All,
}

impl Default for Bar {
    fn default() -> Self {
        Bar {
            edge: Edge::Bottom,
            height: 32,
            mode: BarMode::Centered,
            monitors: Default::default(),
            layouts: Default::default(),
            hide_pins: false,
            hide_tray: false,
            hide_clock: false,
            floating_margin: 8,
            floating_max_width: 0,
            blur: true,
            theme: ThemeMode::System,
            show_date: true,
            task_scope: TaskScope::Monitor,
            task_area_max_width: 1600,
            task_max_width: 200,
            task_labels: true,
            tray_on_all_monitors: false,
            auto_hide: true,
            smart_hide: false,
            hide_delay_ms: 400,
            hide_while_typing: true,
            centered_max_width_pct: 60,
            folder_open_on_hover: false,
            icon_size: 16,
            auto_icon_size: true,
            button_width: 0,
            previews: true,
            snapshots: true,
            preview_audio: true,
            peek: true,
            app_badges: true,
            app_progress: true,
            attention: true,
            group_windows: true,
            show_desktops: true,
            all_desktops: false,
            media_player: false,
            volume_icon: true,
            wifi_signal: true,
            batteries: true,
            perf_widget: false,
            perf_network: false,
            privacy_dot: true,
        }
    }
}

/// One monitor's bar layout. Unset fields follow the main bar settings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorLayout {
    pub mode: Option<BarMode>,
    pub edge: Option<Edge>,
    /// Bar pins on this monitor's bar.
    pub pins: Option<bool>,
    /// Tray icons; by default only the main monitor (or all with tray_on_all_monitors).
    pub tray: Option<bool>,
    pub clock: Option<bool>,
}

impl Bar {
    pub fn mode_for(&self, monitor_number: usize) -> BarMode {
        let key = monitor_number.to_string();
        self.layouts
            .get(&key)
            .and_then(|l| l.mode)
            .or_else(|| self.monitors.get(&key).copied())
            .unwrap_or(self.mode)
    }

    pub fn layout_for(&self, monitor_number: usize) -> MonitorLayout {
        self.layouts
            .get(&monitor_number.to_string())
            .cloned()
            .unwrap_or_default()
    }

    pub fn edge_for(&self, monitor_number: usize) -> Edge {
        self.layout_for(monitor_number).edge.unwrap_or(self.edge)
    }

    /// The settings one monitor's bar draws with: its own edge and parts.
    pub fn for_monitor(&self, monitor_number: usize, main_monitor: bool) -> Bar {
        let l = self.layout_for(monitor_number);
        let mut b = self.clone();
        b.edge = l.edge.unwrap_or(self.edge);
        b.hide_pins = !l.pins.unwrap_or(true);
        b.hide_clock = !l.clock.unwrap_or(true);
        b.hide_tray = !l.tray.unwrap_or(main_monitor || self.tray_on_all_monitors);
        b
    }

    pub fn clamped_height(&self) -> u32 {
        self.height.clamp(24, 64)
    }

    /// The icon size the bar draws with, in DIPs.
    pub fn effective_icon(&self) -> f32 {
        if self.auto_icon_size {
            ((self.clamped_height() as f32 - 8.0) * 0.62)
                .round()
                .clamp(16.0, 48.0)
        } else {
            // Bigger ones would be cut off by the bar's edges.
            self.icon_size.clamp(12, 48).min(self.clamped_height() - 4) as f32
        }
    }
}

impl Default for General {
    fn default() -> Self {
        General {
            replace_taskbar: true,
            restart_after_crash: true,
            start_with_windows: true,
            updates: None,
            check_updates: None,
            confirm_presses: 3,
            density: Density::Normal,
            text_scale: 100,
            animations: Animations::On,
            hide_in_fullscreen: true,
            middle_click_in_games: false,
            quiet_while_gaming: true,
            quiet_apps: Vec::new(),
            quiet_strong: false,
        }
    }
}

impl Default for Hotkeys {
    fn default() -> Self {
        Hotkeys {
            menu: "Alt+`".into(),
            windows: "Alt+Shift+W".into(),
            quick_settings: "Alt+Shift+Q".into(),
            apps: "Alt+Shift+A".into(),
            layout: "Alt+Shift+L".into(),
            zone_editor: "Alt+Shift+Z".into(),
            escape_hatch: "Ctrl+Alt+Shift+B".into(),
            mixer: "Alt+Shift+V".into(),
            clipboard: "Alt+Shift+C".into(),
            notes: String::new(),
        }
    }
}

impl Default for Mouse {
    fn default() -> Self {
        Mouse {
            menu_click: None,
            wheel_double_click: None,
            desktop_right_click: true,
            zone_trigger: None,
            zone_right_click: None,
        }
    }
}

const HEADER: &str = "# Beckon settings. Saved changes apply right away.\n\
# Hotkeys look like \"Ctrl+Alt+K\" or \"Alt+Shift+F2\"; an empty string turns one off.\n\n";

/// Changes config.toml in place with `edit`, keeping everything else in it
/// (comments, unknown settings). Nothing is written when `edit` returns false,
/// or when the file can't be read or parsed: the user's other settings would
/// be lost.
pub fn edit_file(edit: impl FnOnce(&mut toml_edit::DocumentMut) -> bool) {
    let file = crate::paths::config_file();
    let Some(text) = crate::util::read_for_rewrite(&file) else {
        return;
    };
    let mut doc: toml_edit::DocumentMut = match text.parse() {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("config.toml has a syntax error, not changed: {e}");
            return;
        }
    };
    if !edit(&mut doc) {
        return;
    }
    if let Err(e) = crate::util::write_durable(&file, doc.to_string()) {
        tracing::error!("could not save config.toml: {e}");
    }
}

impl Config {
    /// The settings to go by, also when config.toml doesn't work: then the last
    /// ones that did (see `good`), or the defaults.
    pub fn load_usable() -> Config {
        Config::load().unwrap_or_else(|e| {
            tracing::error!("config error: {e}");
            crate::good::last(&crate::paths::config_file()).unwrap_or_default()
        })
    }

    /// Loads the config, writing the defaults on first run. A broken file is
    /// an error: a running Beckon then keeps the settings it has.
    pub fn load() -> Result<Config, String> {
        let path = crate::paths::config_file();
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .inspect(|_| crate::good::keep(&path, &text))
                .map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match toml::to_string_pretty(&cfg) {
                    Ok(body) => {
                        if let Err(e) = std::fs::write(&path, format!("{HEADER}{body}")) {
                            tracing::warn!("could not write default config: {e}");
                        }
                    }
                    Err(e) => tracing::warn!("could not serialize default config: {e}"),
                }
                Ok(cfg)
            }
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.hotkeys.windows, "Alt+Shift+W");
        assert_eq!(back.mouse.menu_click(), MenuClick::Right);
        assert!(back.mouse.desktop_right_click);
    }

    #[test]
    fn chosen_icon_size_fits_the_bar() {
        let icon = |height, icon_size| {
            Bar {
                height,
                icon_size,
                auto_icon_size: false,
                ..Default::default()
            }
            .effective_icon()
        };
        assert_eq!(icon(64, 48), 48.0);
        assert_eq!(icon(40, 48), 36.0);
        assert_eq!(icon(24, 12), 12.0);
    }

    #[test]
    fn zone_trigger_follows_old_right_click_setting() {
        let m = |t: &str| toml::from_str::<Config>(t).unwrap().mouse.zone_trigger();
        assert_eq!(m(""), ZoneTrigger::Click);
        assert_eq!(m("[mouse]\nzone_right_click = true\n"), ZoneTrigger::Click);
        assert_eq!(m("[mouse]\nzone_right_click = false\n"), ZoneTrigger::Off);
        assert_eq!(
            m("[mouse]\nzone_right_click = false\nzone_trigger = \"shift\"\n"),
            ZoneTrigger::Shift
        );
    }

    #[test]
    fn updates_follow_the_old_switch() {
        let g = |t: &str| toml::from_str::<Config>(t).unwrap().general;
        assert_eq!(g("").updates(), Updates::Tell);
        assert!(g("").updates_undecided());
        // Every config written so far has the old default in it.
        let old = g("[general]\ncheck_updates = true\n");
        assert_eq!(old.updates(), Updates::Tell);
        assert!(old.updates_undecided());
        // Turned off stays off, without a question.
        let off = g("[general]\ncheck_updates = false\n");
        assert_eq!(off.updates(), Updates::Off);
        assert!(!off.updates_undecided());
        let auto = g("[general]\ncheck_updates = false\nupdates = \"auto\"\n");
        assert_eq!(auto.updates(), Updates::Auto);
        assert!(!auto.updates_undecided());
    }

    #[test]
    fn menu_click_follows_old_wheel_setting() {
        let m = |t: &str| toml::from_str::<Config>(t).unwrap().mouse.menu_click();
        // The old default (on) moves to the new default.
        assert_eq!(m("[mouse]\nwheel_double_click = true\n"), MenuClick::Right);
        // Turned off stays off.
        assert_eq!(m("[mouse]\nwheel_double_click = false\n"), MenuClick::Off);
        // A choice made in Settings wins over the old key, which Settings leaves in the file.
        assert_eq!(
            m("[mouse]\nwheel_double_click = false\nmenu_click = \"wheel\"\n"),
            MenuClick::Wheel
        );
        assert_eq!(m(""), MenuClick::Right);
    }

    #[test]
    fn start_opens_on_pointer_monitor_by_default() {
        assert_eq!(
            Config::default().windows_shortcuts.start_position,
            "pointer_monitor"
        );
        // A config written before the setting existed has no key: it follows the default.
        let cfg: Config = toml::from_str("[windows_shortcuts]\nstart = true\n").unwrap();
        assert_eq!(cfg.windows_shortcuts.start_position, "pointer_monitor");
        // A value picked in Settings is kept.
        let cfg: Config =
            toml::from_str("[windows_shortcuts]\nstart_position = \"focused\"\n").unwrap();
        assert_eq!(cfg.windows_shortcuts.start_position, "focused");
    }

    #[test]
    fn partial_file_uses_defaults() {
        let cfg: Config = toml::from_str("[general]\nreplace_taskbar = false\n").unwrap();
        assert!(!cfg.general.replace_taskbar);
        assert_eq!(cfg.hotkeys.menu, "Alt+`");
    }

    #[test]
    fn startup_window_choices() {
        let cfg: Config =
            toml::from_str("[startup.apps]\n\"steam.exe\" = \"minimized\"\n").unwrap();
        assert_eq!(cfg.startup.apps["steam.exe"], "minimized");
        assert!(Config::default().startup.apps.is_empty());
    }

    #[test]
    fn per_monitor_modes() {
        let cfg: Config =
            toml::from_str("[bar]\nmode = \"docked\"\nmonitors = { \"2\" = \"floating\" }\n")
                .unwrap();
        assert_eq!(cfg.bar.mode_for(1), BarMode::Docked);
        assert_eq!(cfg.bar.mode_for(2), BarMode::Floating);
    }

    #[test]
    fn per_monitor_layouts() {
        let cfg: Config = toml::from_str(
            "[bar]\nmode = \"centered\"\nmonitors = { \"2\" = \"floating\" }\n\
             [bar.layouts.2]\nmode = \"docked\"\nedge = \"top\"\npins = false\ntray = true\n",
        )
        .unwrap();
        assert_eq!(cfg.bar.mode_for(2), BarMode::Docked);
        assert_eq!(cfg.bar.edge_for(2), Edge::Top);
        assert_eq!(cfg.bar.edge_for(1), Edge::Bottom);
        let b = cfg.bar.for_monitor(2, false);
        assert!(b.hide_pins && !b.hide_tray && !b.hide_clock);
        let main = cfg.bar.for_monitor(1, true);
        assert!(!main.hide_tray && !main.hide_pins);
        assert!(cfg.bar.for_monitor(3, false).hide_tray);
    }

    #[test]
    fn a_change_of_an_older_key_counts() {
        let c = |t: &str| toml::from_str::<Config>(t).unwrap();
        assert_ne!(
            c("[mouse]\nzone_right_click = true\n"),
            c("[mouse]\nzone_right_click = false\n")
        );
        assert_eq!(c("[mouse]\n"), Config::default());
    }
}
