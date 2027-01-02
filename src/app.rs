//! The core loop: one UI thread, one hidden main window, a Win32 message loop.

use std::cell::RefCell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{RegisterPowerSettingNotification, POWERBROADCAST_SETTING};
use windows::Win32::System::SystemServices::{
    GUID_ACDC_POWER_SOURCE, GUID_BATTERY_PERCENTAGE_REMAINING, GUID_CONSOLE_DISPLAY_STATE,
};
use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, Updates};
use crate::hotkey::Hotkeys;
use crate::state::State;
use crate::{taskbar, util};

pub const WM_BECKON_ACTION: u32 = WM_APP + 1;
pub const WM_BECKON_CONFIG_CHANGED: u32 = WM_APP + 2;
pub const WM_BECKON_PAUSE: u32 = WM_APP + 3;
pub const WM_BECKON_REBUILD: u32 = WM_APP + 6;
pub const WM_BECKON_QUIT: u32 = WM_APP + 4;
/// WPARAM of WM_BECKON_QUIT from the updater: exit for the new version, even
/// as the shell (no hand-back to Explorer; the updater starts the new Beckon).
pub const QUIT_FOR_UPDATE: usize = 2;
/// Another process asks for a problem report (see `report::from_outside`).
pub const WM_BECKON_REPORT: u32 = WM_APP + 81;
/// Another process asks to show the startup apps in Settings.
pub const WM_BECKON_STARTUP_APPS: u32 = WM_APP + 82;
/// "Sign in to Beckon" was turned on or off (by the process that asked).
pub const WM_BECKON_SHELL_SET: u32 = WM_APP + 83;
const WM_BECKON_TASKBAR_SHOWN: u32 = WM_APP + 5;

const TIMER_CONFIG_DEBOUNCE: usize = 1;
const TIMER_REBUILD_DEBOUNCE: usize = 2;
const TIMER_WINDOWS_DEBOUNCE: usize = 3;
const TIMER_TRAY_DEBOUNCE: usize = 4;
const TIMER_NOTES_POLL: usize = 5;
const TIMER_UPDATE_CHECK: usize = 6;
/// App sound rules look for apps that opened their sound.
const TIMER_APP_RULES: usize = 7;
/// Logs memory use: a minute after start, then every 30 minutes.
const TIMER_STATS: usize = 8;
/// Shell mode: app-bar full-screen notices.
const TIMER_SHELL: usize = 9;
/// Shell mode: look for new notifications to pop up (fallback toasts).
const TIMER_TOASTS: usize = 10;
/// A minute after the last panel closed: give memory back.
const TIMER_TRIM: usize = 20;
/// Checks that the input hooks still run (see `App::watch_hooks`).
const TIMER_HOOK_WATCH: usize = 21;
/// Icons read in the background are waiting to be shown (one shot).
const TIMER_ICONS: usize = 22;
/// A downloaded update waits for a good moment.
const TIMER_UPDATE_WAITS: usize = 23;
/// The question about updates, or news about one, waits for someone to be there.
const TIMER_UPDATE_TALK: usize = 24;
/// This version has run long enough to be kept (see `trial`).
const TIMER_TRIAL: usize = 25;
const HOOK_WATCH_MS: u32 = 10_000;

thread_local! {
    /// `tray::CHANGED_*` bits gathered until the tray debounce timer fires.
    static TRAY_DIRTY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The window list needs a full refresh, not just the changed titles.
    static LIST_DIRTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// When the first window event came that is not refreshed for yet.
    static DIRTY_SINCE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Which part of the cursor menu a trigger opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSection {
    Full,
    Windows,
    QuickSettings,
    Apps,
    Layout,
    /// Clipboard history and pinned snippets.
    Clipboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Menu(MenuSection),
    ZonesToggle,
    /// The user began to move or resize a window; the point is where the
    /// button went down.
    DragStarted,
    /// The left button went down on a window that is in a zone.
    ZonedPress,
    /// It ended; the point is where the button was let go.
    DragEnded,
    EscapeHatch,
    ZoneEditor,
    /// The start menu; the point is the Beckon button's inner edge.
    Start,
    /// The start menu from the Windows key; the point is the cursor.
    StartFromKey,
    /// The volume mixer.
    Mixer,
    /// Quick notes at the pointer.
    Notes,
    /// Switch to the profile at this index of `profiles::list()`.
    Profile(usize),
    /// Double right-click: the menu, after closing the context menu the first
    /// click may have opened in the app.
    MenuFromRightClick,
    /// One right-click on Explorer's desktop: the menu on empty space, or
    /// Explorer's own menu when it was on an icon.
    DesktopRightClick,
    /// Explorer has an icon under the held-back right-press at the point:
    /// hand the press back to it.
    DesktopIcon,
}

impl Action {
    /// The number of each action is its place here. Another version of Beckon
    /// may be the one that posts them, so the places must stay.
    const NUMBERED: [Action; 20] = [
        Action::None,
        Action::Menu(MenuSection::Full),
        Action::Menu(MenuSection::Windows),
        Action::Menu(MenuSection::QuickSettings),
        Action::Menu(MenuSection::Apps),
        Action::Menu(MenuSection::Layout),
        Action::ZonesToggle,
        Action::DragEnded,
        Action::EscapeHatch,
        Action::ZoneEditor,
        Action::Start,
        Action::StartFromKey,
        Action::Mixer,
        Action::Menu(MenuSection::Clipboard),
        Action::Notes,
        Action::MenuFromRightClick,
        Action::DesktopRightClick,
        Action::DesktopIcon,
        Action::DragStarted,
        Action::ZonedPress,
    ];

    pub fn to_wparam(self) -> usize {
        match self {
            Action::Profile(i) => 100 + i,
            _ => Self::NUMBERED.iter().position(|a| *a == self).unwrap_or(0),
        }
    }

    pub fn from_wparam(v: usize) -> Action {
        match v {
            100..200 => Action::Profile(v - 100),
            _ => Self::NUMBERED.get(v).copied().unwrap_or(Action::None),
        }
    }
}

/// Closes a standard context menu another app has open (its first right-click
/// of a double right-click opened it). Other kinds of menu close by themselves
/// when Beckon's menu takes the focus.
fn close_context_menus() {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetForegroundWindow, IsWindowVisible, WM_CANCELMODE,
    };
    unsafe {
        let Ok(menu) = FindWindowW(windows::core::w!("#32768"), None) else {
            return;
        };
        if !IsWindowVisible(menu).as_bool() {
            return;
        }
        let fg = GetForegroundWindow();
        if !fg.is_invalid() {
            crate::util::post(fg, WM_CANCELMODE, 0, 0);
        }
    }
}

/// True when an icon of Explorer's desktop is under `pt` (asked through MSAA,
/// which the desktop's list view answers without any memory sharing).
fn desktop_icon_at(pt: POINT) -> bool {
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{AccessibleObjectFromPoint, IAccessible};
    const ROLE_SYSTEM_LISTITEM: i32 = 34;
    unsafe {
        let mut acc: Option<IAccessible> = None;
        let mut child = VARIANT::default();
        if AccessibleObjectFromPoint(pt, &mut acc, &mut child).is_err() {
            return false;
        }
        let Some(acc) = acc else {
            return false;
        };
        match acc.get_accRole(&child) {
            Ok(role) => i32::try_from(&role).is_ok_and(|r| r == ROLE_SYSTEM_LISTITEM),
            Err(_) => false,
        }
    }
}

/// One right-click on Explorer's desktop: an icon gets the click back, empty
/// space opens the menu. Decided on a short-lived thread, because asking
/// Explorer can block while it is busy, and this (main) thread also runs the
/// low-level mouse hook, which Windows drops when it stalls.
fn desktop_right_click(main: HWND, at: POINT) {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    /// Whether the thread runs, and the press it should look at next.
    static ASKED: std::sync::Mutex<(bool, Option<POINT>)> = std::sync::Mutex::new((false, None));
    fn asked() -> std::sync::MutexGuard<'static, (bool, Option<POINT>)> {
        ASKED.lock().unwrap_or_else(|e| e.into_inner())
    }
    {
        let mut a = asked();
        a.1 = Some(at);
        if a.0 {
            // Still waiting on Explorer for an earlier press: this newer one
            // takes its place when the answer is in.
            return;
        }
        a.0 = true;
    }
    let main = main.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("desktop click".into())
        .spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
            loop {
                let at = {
                    let mut a = asked();
                    let Some(at) = a.1.take() else {
                        a.0 = false;
                        break;
                    };
                    at
                };
                // The press itself is handed back on the main thread, which
                // also runs the hook that sees the button's release.
                let action = if desktop_icon_at(at) {
                    Action::DesktopIcon
                } else {
                    Action::Menu(MenuSection::Full)
                };
                if asked().1.is_none() {
                    post_action(util::isize_to_hwnd(main), action, at);
                }
            }
            if com {
                unsafe { CoUninitialize() };
            }
        });
    if spawned.is_err() {
        *asked() = (false, None);
    }
}

struct App {
    hwnd: HWND,
    config: Config,
    state: State,
    hotkeys: Hotkeys,
    /// Profile names by the index their hotkey was registered with.
    profile_names: Vec<String>,
    /// What the input hooks had seen at the last watchdog check.
    hook_seen: Option<HookSeen>,
    /// The settings files as last read (see `reload_config`).
    stamps: FileStamps,
    /// The hooks were installed again and still see nothing.
    hook_retry: bool,
    /// The last check found that the hooks missed something.
    hook_blind: bool,
    /// When the hooks were last installed again.
    hook_fixed: Option<std::time::Instant>,
    show_hook: HWINEVENTHOOK,
    paused: bool,
    /// Set when no bar could be created; the stock taskbar stays so the user is never left without one.
    bars_broken: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static MAIN_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static TASKBAR_CREATED_MSG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static IS_GAME_MSG: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static PENDING_MENU: std::cell::Cell<Option<(MenuSection, POINT, HWND)>> = const { std::cell::Cell::new(None) };
    static PENDING_CFG: RefCell<Option<Config>> = const { RefCell::new(None) };
    static PENDING_OVERLAY: std::cell::Cell<Option<Overlay>> = const { std::cell::Cell::new(None) };
    static PENDING_START: std::cell::Cell<Option<(POINT, HWND)>> = const { std::cell::Cell::new(None) };
    static PENDING_MIXER: std::cell::Cell<Option<POINT>> = const { std::cell::Cell::new(None) };
    static PENDING_NOTES: std::cell::Cell<Option<crate::theme::Theme>> = const { std::cell::Cell::new(None) };
    /// A character typed on the desktop, to put in the start menu's search box.
    static PENDING_TYPED: std::cell::Cell<Option<char>> = const { std::cell::Cell::new(None) };
}

/// Re-reads config.toml and re-applies everything shortly (after a profile
/// was switched or its hotkey changed).
pub fn reapply_soon() {
    unsafe {
        let _ = SetTimer(Some(main_hwnd()), TIMER_CONFIG_DEBOUNCE, 60, None);
    }
}

/// Beckon's main (hidden) window.
pub fn main_hwnd() -> HWND {
    util::isize_to_hwnd(MAIN_HWND.with(|c| c.get()))
}

/// The lock screen, or sleep, kept key releases and pointer moves from the hooks.
fn keys_forgotten() {
    crate::hooks::forget_keys();
    with_app(App::hooks_unseen);
}

/// Opens Beckon's settings.
pub fn open_settings(main: HWND) {
    crate::settings::open(main);
}

thread_local! {
    static SELF_BROADCAST_AT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Call before broadcasting TaskbarCreated ourselves, so we don't react to it.
pub fn note_self_broadcast() {
    let now = util::now_ms();
    SELF_BROADCAST_AT.with(|c| c.set(now));
}

/// Shows the new list of batteries everywhere.
fn batteries_changed() {
    crate::bar::repaint_all();
    crate::menu::on_batteries();
}

/// Shows the new Wi-Fi signal everywhere.
fn wifi_changed() {
    crate::bar::repaint_all();
    crate::menu::on_wifi();
}

fn recent_self_broadcast() -> bool {
    let now = util::now_ms();
    let at = SELF_BROADCAST_AT.with(|c| c.get());
    at != 0 && now.saturating_sub(at) < 3000
}

/// Zone overlay work, run outside the app borrow because it creates windows.
#[derive(Clone, Copy)]
enum Overlay {
    DragStarted(HWND, POINT, crate::drag::Options),
    DragToggle,
    DragEnded(POINT),
    Editor(POINT, crate::theme::Theme, u32),
}

fn run_pending_overlay() {
    match PENDING_OVERLAY.with(|p| p.take()) {
        Some(Overlay::DragStarted(h, at, o)) => crate::drag::started(h, at, o),
        Some(Overlay::DragToggle) => crate::drag::toggle(),
        Some(Overlay::DragEnded(at)) => crate::drag::ended(at),
        Some(Overlay::Editor(at, theme, gap)) => crate::overlay::open_editor(at, theme, gap),
        None => {}
    }
}

/// What to do with startup apps' windows (`[startup.apps]`). None if the app
/// state is busy.
pub fn startup_window_rules() -> Option<std::collections::BTreeMap<String, String>> {
    with_app(|a| a.config.startup.apps.clone())
}

/// Runs `f` on the app state. Creating or destroying windows inside `f` makes Windows
/// send messages straight back to our window procedures on this thread; those
/// re-entrant calls find the state busy and get None instead of panicking.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| match a.try_borrow_mut() {
        Ok(mut app) => app.as_mut().map(f),
        Err(_) => {
            tracing::debug!("app state busy (re-entrant message)");
            None
        }
    })
}

impl App {
    /// The hook watchdog starts over.
    fn hooks_unseen(&mut self) {
        self.hook_seen = None;
        self.hook_blind = false;
    }

    fn wants_taskbar_hidden(&self) -> bool {
        self.config.general.replace_taskbar && !self.paused && !self.bars_broken
    }

    fn apply_taskbar(&mut self) {
        if crate::shell::active() {
            return;
        }
        if self.wants_taskbar_hidden() {
            taskbar::hide(&mut self.state);
        } else if self.state.taskbar_hidden {
            taskbar::restore(&mut self.state);
        }
    }

    /// Builds the bars, or removes them while paused. If bars should exist but none
    /// could be created, the stock taskbar comes back.
    fn apply_bars(&mut self) {
        crate::settings::on_theme_changed(self.config.bar.theme);
        if self.paused {
            crate::bar::destroy_all();
            return;
        }
        let was_broken = std::mem::take(&mut self.bars_broken);
        crate::bar::rebuild(&self.config.bar, self.hwnd);
        let expected = crate::monitors::all()
            .iter()
            .any(|m| self.config.bar.mode_for(m.number) != crate::config::BarMode::Off);
        if expected && crate::bar::count() == 0 {
            tracing::error!("no bar could be created; keeping the Windows taskbar");
            self.bars_broken = true;
        }
        if self.bars_broken != was_broken {
            // The Windows taskbar and tray come back, or go again.
            self.apply_taskbar();
            self.apply_tray();
        }
    }

    fn apply_all(&mut self) {
        let g = &self.config.general;
        crate::render::set_ui(
            crate::render::text_scale_for(g.text_scale),
            g.density.factor(),
            self.config.bar.effective_icon(),
        );
        crate::anim::set(g.animations);
        crate::footer::set_presses(g.confirm_presses);
        crate::bar::set_mixer_all_devices(self.config.mixer.all_devices);
        crate::bt::set_enabled(
            self.config.mixer.bluetooth_battery,
            util::hwnd_to_isize(self.hwnd),
        );
        crate::clipboard::set_enabled(self.config.clipboard.history);
        crate::snapshot::set_enabled(self.config.bar.snapshots);
        crate::preview::set_audio(self.config.bar.preview_audio);
        crate::preview::set_peek(self.config.bar.peek);
        crate::osd::set_options(
            self.config.windows_shortcuts.volume_osd && !self.paused,
            self.config.bar.theme,
        );
        if crate::zones::gap() != self.config.zones.gap {
            crate::zones::set_gap(self.config.zones.gap);
            crate::zoned::zones_changed();
        }
        crate::calendar::set_options(&self.config.clock);
        crate::dnd::apply(&self.config.dnd);
        crate::theme::set_options(&self.config.theme, self.config.bar.theme);
        crate::alttab::set_all_desktops(self.config.windows_shortcuts.alt_tab_all_desktops);
        crate::winlist::set_all_desktops(self.config.bar.all_desktops);
        crate::winlist::refresh();
        if self.config.search.files {
            crate::find::warm_up();
        }
        crate::learn::set_enabled(self.config.search.learn);
        self.bars_broken = false;
        self.apply_taskbar();
        self.apply_bars();
        self.apply_tray();
        crate::desktop::apply(&self.config.desktop, self.hwnd);
    }

    /// Hosts the tray while Beckon's bars replace the taskbar.
    fn apply_tray(&mut self) {
        let t = &self.config.tray;
        // As the shell, the tray window is where apps (tray icons, app bars)
        // find "the taskbar", so it always runs.
        if crate::shell::active()
            || (t.enabled && self.wants_taskbar_hidden() && crate::bar::count() > 0)
        {
            crate::tray::start(self.hwnd, &t.pinned, &t.hidden, t.show_all);
            crate::tray::set_options(&t.pinned, &t.hidden, t.show_all);
        } else {
            crate::trayui::close_flyout();
            crate::tray::stop();
        }
        crate::perf::set_network(self.config.bar.perf_network);
        crate::privacy::set_enabled(
            self.config.bar.privacy_dot && self.wants_taskbar_hidden() && crate::bar::count() > 0,
        );
        crate::wifi::set_enabled(
            self.config.bar.wifi_signal && self.wants_taskbar_hidden() && crate::bar::count() > 0,
            util::hwnd_to_isize(self.hwnd),
        );
        crate::badges::apply(
            self.config.bar.app_badges,
            self.config.bar.app_progress,
            self.config.bar.attention,
            self.wants_taskbar_hidden() && crate::bar::count() > 0,
        );
    }

    fn register_inputs(&mut self) {
        self.register_hotkeys();
        self.register_hooks();
    }

    fn register_hotkeys(&mut self) {
        self.hotkeys.unregister(self.hwnd);
        let h = &self.config.hotkeys;
        let list = [
            (Action::Menu(MenuSection::Full), h.menu.as_str()),
            (Action::Menu(MenuSection::Windows), h.windows.as_str()),
            (
                Action::Menu(MenuSection::QuickSettings),
                h.quick_settings.as_str(),
            ),
            (Action::Menu(MenuSection::Apps), h.apps.as_str()),
            (Action::Menu(MenuSection::Layout), h.layout.as_str()),
            (Action::ZoneEditor, h.zone_editor.as_str()),
            (Action::EscapeHatch, h.escape_hatch.as_str()),
            (Action::Mixer, h.mixer.as_str()),
            (Action::Menu(MenuSection::Clipboard), h.clipboard.as_str()),
            (Action::Notes, h.notes.as_str()),
        ];
        let profiles = crate::profiles::list();
        let profile_keys: Vec<(Action, String)> = profiles
            .iter()
            .enumerate()
            // Hotkey ids 100..200 belong to profiles.
            .filter(|(i, p)| *i < 100 && !p.hotkey.trim().is_empty())
            .map(|(i, p)| (Action::Profile(i), p.hotkey.clone()))
            .collect();
        self.profile_names = profiles.into_iter().map(|p| p.name).collect();
        let mut list = list.to_vec();
        list.extend(profile_keys.iter().map(|(a, k)| (*a, k.as_str())));
        let (hk, _problems) = Hotkeys::register(self.hwnd, &list);
        self.hotkeys = hk;
    }

    /// Windows removes a low-level hook that answers too slowly a few times
    /// (a stalled thread), without telling its owner: double right-click,
    /// zones, the Win shortcuts and edge reveal would then be dead until
    /// Beckon restarts. Every few seconds this compares what the hooks saw
    /// with what happened (see `HookSeen::blind_since`), and installs them
    /// again when they missed something twice in a row: a program can move the
    /// pointer, or count as input, without a hook running, but a hook that is
    /// gone stays silent. Input to an admin window is hidden from the hooks
    /// too, so with one in front there is nothing to tell. The lock screen
    /// hides input as well and looks the same, so one try is made per blind
    /// spell.
    fn watch_hooks(&mut self) {
        use windows::Win32::System::SystemInformation::GetTickCount64;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        // The pointer can't be read while the screen saver or the lock screen
        // is up. That is no move, and their input is hidden from the hooks.
        let pos = (!util::admin_in_front()).then(try_cursor_pos).flatten();
        let Some(pos) = pos else {
            self.hooks_unseen();
            return;
        };
        let mut li = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        unsafe {
            let _ = GetLastInputInfo(&mut li);
        }
        let now = HookSeen {
            mouse: crate::mouse::hook_calls(),
            keys: crate::winkey::hook_calls(),
            pos: (pos.x, pos.y),
            input: li.dwTime,
        };
        let Some(before) = self.hook_seen.replace(now) else {
            return;
        };
        let mouse_ran = now.mouse != before.mouse;
        let keys_ran = now.keys != before.keys;
        if mouse_ran || keys_ran {
            // A hook ran: they are alive.
            if std::mem::take(&mut self.hook_retry) {
                tracing::info!(mouse_ran, keys_ran, "the input hooks see input again");
            }
        }
        let (mouse_blind, all_blind) = now.blind_since(&before);
        let blind =
            crate::mouse::hook_live() && (mouse_blind || (all_blind && crate::winkey::hook_live()));
        let twice = std::mem::replace(&mut self.hook_blind, blind) && blind;
        // Not more than once in two minutes either: moving between an admin
        // window and others must not churn the hooks.
        let recently = self
            .hook_fixed
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(120));
        if !twice || self.hook_retry || recently {
            return;
        }
        self.hook_retry = true;
        self.hook_fixed = Some(std::time::Instant::now());
        crate::stats::count("input hooks installed again");
        // Both ticks are the low half of the same clock.
        let idle_ms = (unsafe { GetTickCount64() } as u32).wrapping_sub(now.input);
        tracing::warn!(
            mouse_blind,
            all_blind,
            keys_ran,
            idle_ms,
            moved = ?(now.pos.0 - before.pos.0, now.pos.1 - before.pos.1),
            front = util::front_exe().unwrap_or_default(),
            "the input hooks saw nothing while there was input; installing them again"
        );
        crate::trail::note("input was missed: the hooks are installed again");
        crate::hooks::renew_mouse();
        self.register_hooks();
        self.hooks_unseen();
    }

    fn register_hooks(&mut self) {
        crate::gamemode::set_options(
            self.config.general.hide_in_fullscreen,
            self.config.general.middle_click_in_games,
        );
        crate::quiet::set_options(
            self.config.general.quiet_while_gaming && !self.paused,
            self.config.general.quiet_strong,
            &self.config.general.quiet_apps,
        );
        // Paused, the clicks belong to the apps and Explorer again.
        crate::mouse::set_options(
            if self.paused {
                crate::config::MenuClick::Off
            } else {
                self.config.mouse.menu_click()
            },
            self.config.mouse.desktop_right_click && !self.paused,
            self.config.mouse.zone_trigger() != crate::config::ZoneTrigger::Off && !self.paused,
        );
        let keys = crate::winkey::KeyOptions {
            overrides: crate::winkey::Overrides::from_config(&self.config.windows_shortcuts),
            type_desktop: self.config.search.type_on_desktop,
            hide_typing: self.config.bar.hide_while_typing,
        };
        // Re-install so the hook picks up which shortcuts are on. An open Alt+Tab
        // switcher would miss its Alt release meanwhile: close it.
        if crate::alttab::is_active() {
            crate::winkey::end_alt_tab();
            crate::alttab::handle(crate::alttab::Op::Cancel, 0);
        }
        crate::hooks::set_keys((keys.any() && !self.paused).then_some(keys));
    }

    /// Something in the config folder changed. Only the files that really
    /// changed are read again: the folder also holds the quick notes (saved
    /// as you type), marker files and temporary files, and a full reload for
    /// each of those repainted every bar and re-registered every hotkey.
    fn reload_config(&mut self) {
        let now = FileStamps::read();
        let before = std::mem::replace(&mut self.stamps, now.clone());
        if now.zones != before.zones {
            crate::zones::load();
            crate::zoned::zones_changed();
        }
        if now.pins != before.pins && crate::bar::reload_pins() {
            crate::settings::on_pins_changed();
        }
        if now.rules != before.rules {
            crate::apprules::reload();
            // Looked at right away, not at the next session: with the first
            // rule, that look only notes which apps already run, and the app
            // the rule is for would count as one of them.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_APP_RULES, 10, None);
            }
        }
        let mut hotkeys_done = false;
        if now.config != before.config {
            match Config::load() {
                Ok(cfg) => {
                    if cfg != self.config {
                        tracing::info!("config reloaded");
                        crate::trail::note("settings changed");
                        self.config = cfg;
                        crate::install::apply_autostart(self.config.general.start_with_windows);
                        crate::settings::on_config_changed();
                        unsafe {
                            // "Install automatically" may have been chosen now.
                            let _ = SetTimer(Some(self.hwnd), TIMER_UPDATE_WAITS, 1000, None);
                        }
                        self.register_inputs();
                        self.apply_all();
                        hotkeys_done = true;
                    }
                }
                Err(e) => tracing::error!("config not applied, keeping previous settings: {e}"),
            }
        }
        // Profile hotkeys live in the profile files, not in config.toml.
        if now.profiles != before.profiles && !hotkeys_done {
            self.register_hotkeys();
        }
    }

    fn perform(&mut self, action: Action, at: Option<POINT>) {
        // A right-press held back from Explorer's desktop is still handed back.
        if self.paused && !matches!(action, Action::EscapeHatch | Action::DesktopIcon) {
            return;
        }
        let at = at.unwrap_or_else(cursor_pos);
        if !matches!(
            action,
            Action::None | Action::ZonedPress | Action::DragStarted | Action::DragEnded
        ) {
            crate::trail::note(format!("asked for {action:?}"));
        }
        match action {
            Action::None => {}
            Action::Profile(i) => {
                // By the name registered with the hotkey: the list may have changed since.
                if let Some(name) = self.profile_names.get(i).cloned() {
                    crate::profiles::apply(&name);
                }
            }
            Action::MenuFromRightClick => {
                close_context_menus();
                self.perform(Action::Menu(MenuSection::Full), Some(at));
            }
            Action::DesktopRightClick => desktop_right_click(self.hwnd, at),
            Action::DesktopIcon => crate::mouse::hand_press_to_explorer(at),
            Action::Menu(section) => {
                tracing::debug!(?section, x = at.x, y = at.y, "menu");
                // The bar comes up on the pointer's monitor, where the menu opens.
                crate::bar::reveal_at(at);
                // Opening creates windows, which must not happen inside this borrow.
                let cfg = self.config.clone();
                let main = self.hwnd;
                PENDING_MENU.with(|p| p.set(Some((section, at, main))));
                PENDING_CFG.with(|p| *p.borrow_mut() = Some(cfg));
            }
            Action::DragStarted => {
                let Some(target) = crate::mouse::moving_window() else {
                    return;
                };
                let o = crate::drag::Options {
                    theme: crate::theme::Theme::current(self.config.bar.theme, false),
                    gap: self.config.zones.gap,
                    trigger: self.config.mouse.zone_trigger(),
                    together: self.config.zones.resize_together,
                };
                PENDING_OVERLAY.with(|p| p.set(Some(Overlay::DragStarted(target, at, o))));
            }
            Action::ZonedPress => crate::drag::pressed(at),
            Action::ZonesToggle => PENDING_OVERLAY.with(|p| p.set(Some(Overlay::DragToggle))),
            Action::DragEnded => PENDING_OVERLAY.with(|p| p.set(Some(Overlay::DragEnded(at)))),
            Action::ZoneEditor => {
                let theme = crate::theme::Theme::current(self.config.bar.theme, false);
                PENDING_OVERLAY
                    .with(|p| p.set(Some(Overlay::Editor(at, theme, self.config.zones.gap))));
            }
            Action::EscapeHatch => self.toggle_pause(),
            Action::Notes => {
                let theme = crate::theme::Theme::current(self.config.bar.theme, false);
                PENDING_NOTES.with(|p| p.set(Some(theme)));
            }
            Action::Mixer => {
                // Opened later, outside this borrow (it creates a window).
                PENDING_MIXER.with(|p| p.set(Some(at)));
            }
            Action::Start | Action::StartFromKey => {
                let mut at_pointer = false;
                let anchor = if action == Action::StartFromKey {
                    match self.config.windows_shortcuts.start_position.as_str() {
                        // At the pointer: the bar there comes up, the menu opens at the pointer.
                        "pointer" => {
                            let _ = crate::bar::start_anchor(at);
                            at_pointer = true;
                            at
                        }
                        // The monitor of the window you're working in.
                        "focused" => {
                            let on = focused_monitor_point().unwrap_or(at);
                            crate::bar::start_anchor(on).unwrap_or(on)
                        }
                        // The default ("pointer_monitor", or anything unknown): the
                        // pointer's monitor, above its bar. The point is the cursor
                        // when Win was released, so focus (or none, e.g. the desktop
                        // in shell mode) doesn't matter.
                        _ => crate::bar::start_anchor(at).unwrap_or(at),
                    }
                } else {
                    at
                };
                crate::start::set_at_pointer(at_pointer);
                PENDING_CFG.with(|p| *p.borrow_mut() = Some(self.config.clone()));
                PENDING_START.with(|p| p.set(Some((anchor, self.hwnd))));
            }
        }
    }

    fn toggle_pause(&mut self) {
        if crate::shell::active() {
            // There is no Windows taskbar to fall back to: bring Explorer back.
            // Posted: leaving destroys the main window, whose WM_DESTROY must
            // reach `shutdown`, which can't run while this call holds the app.
            crate::util::post(self.hwnd, crate::shell::WM_BECKON_SHELL_EXIT, 1, 0);
            return;
        }
        self.paused = !self.paused;
        tracing::info!(paused = self.paused, "pause toggled");
        crate::trail::note(format!("pause toggled paused={}", self.paused));
        self.register_inputs();
        self.apply_all();
    }

    fn shutdown(&mut self) {
        crate::trial::on_quit();
        crate::quiet::restore_all();
        crate::trayui::close_flyout();
        crate::tray::stop();
        crate::badges::stop();
        crate::preview::hide();
        crate::osd::hide();
        crate::snapshot::set_enabled(false);
        crate::winlist::stop();
        crate::audiowatch::stop();
        crate::bar::destroy_all();
        self.hotkeys.unregister(self.hwnd);
        crate::hooks::stop();
        if !self.show_hook.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.show_hook);
            }
        }
        taskbar::restore(&mut self.state);
        crate::shell::teardown();
        self.state.clean_exit = true;
        self.state.save_mine();
        tracing::info!("clean shutdown");
    }
}

/// The center of the monitor that holds the focused window (None for the
/// desktop or no window, where the pointer's monitor is used instead).
fn focused_monitor_point() -> Option<POINT> {
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
    unsafe {
        let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        if crate::gamemode::is_desktop(fg) {
            return None;
        }
        // Beckon's own windows (an open menu, Settings) don't count.
        let pid = crate::util::pid_of(fg);
        if pid == std::process::id() {
            return None;
        }
        let m = MonitorFromWindow(fg, MONITOR_DEFAULTTONULL);
        if m.is_invalid() {
            return None;
        }
        let r = crate::monitors::info(m)?.rcMonitor;
        Some(POINT {
            x: (r.left + r.right) / 2,
            y: (r.top + r.bottom) / 2,
        })
    }
}

/// Size and time of one file, or None if it is missing.
type Stamp = Option<(u64, std::time::SystemTime)>;

/// What the settings files looked like when they were last read, to tell
/// which of them a change in the config folder was about.
#[derive(Clone, Default, PartialEq)]
struct FileStamps {
    config: Stamp,
    pins: Stamp,
    zones: Stamp,
    rules: Stamp,
    /// Every profile file, by name.
    profiles: Vec<(std::ffi::OsString, Stamp)>,
}

impl FileStamps {
    fn of(path: &std::path::Path) -> Stamp {
        let m = std::fs::metadata(path).ok()?;
        Some((m.len(), m.modified().ok()?))
    }

    fn read() -> FileStamps {
        let dir = crate::paths::config_dir();
        let mut profiles: Vec<(std::ffi::OsString, Stamp)> =
            std::fs::read_dir(dir.join("profiles"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| (e.file_name(), Self::of(&e.path())))
                .collect();
        profiles.sort();
        FileStamps {
            config: Self::of(&crate::paths::config_file()),
            pins: Self::of(&dir.join("pins.toml")),
            zones: Self::of(&dir.join("zones.toml")),
            rules: Self::of(&dir.join("app_rules.toml")),
            profiles,
        }
    }
}

/// A sample for the hook watchdog.
#[derive(Clone, Copy)]
struct HookSeen {
    mouse: u32,
    keys: u32,
    pos: (i32, i32),
    /// Tick of the last input of any kind, as Windows reports it.
    input: u32,
}

impl HookSeen {
    /// What the hooks missed since `before`: whether the pointer moved but the
    /// mouse hook did not run, and whether there was input but neither did.
    fn blind_since(&self, before: &HookSeen) -> (bool, bool) {
        let mouse_silent = self.mouse == before.mouse;
        let keys_silent = self.keys == before.keys;
        (
            mouse_silent && self.pos != before.pos,
            mouse_silent && keys_silent && self.input != before.input,
        )
    }
}

/// Where the pointer is; (0, 0) when it can't be read.
fn cursor_pos() -> POINT {
    try_cursor_pos().unwrap_or_default()
}

/// Where the pointer is. None while another desktop is up (screen saver, lock
/// screen, an administrator prompt).
fn try_cursor_pos() -> Option<POINT> {
    let mut p = POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }
        .ok()
        .map(|()| p)
}

/// A screen point as WM_BECKON_ACTION carries it (see `unpack_point`).
pub fn pack_point(p: POINT) -> LPARAM {
    LPARAM((((p.y as u32 as u64) << 32) | (p.x as u32 as u64)) as isize)
}

/// Asks the main window to run `action` at `at`.
pub fn post_action(main: HWND, action: Action, at: POINT) {
    crate::util::post(main, WM_BECKON_ACTION, action.to_wparam(), pack_point(at).0);
}

pub fn unpack_point(l: LPARAM) -> POINT {
    let v = l.0 as u64;
    POINT {
        x: (v & 0xFFFF_FFFF) as u32 as i32,
        y: (v >> 32) as u32 as i32,
    }
}

/// Opens a menu requested during the last app-state borrow.
fn panel_open() -> bool {
    crate::start::is_visible()
        || crate::menu::is_visible()
        || crate::mixer::is_open()
        || crate::notes::is_open()
        || crate::folders::is_open()
        || crate::trayui::flyout_open()
        || crate::popup::is_open()
}

/// A panel or window of Beckon that someone may be using.
pub fn something_open() -> bool {
    panel_open()
        || crate::settings::is_open()
        || crate::qnotes::is_open()
        || crate::report::window::is_open()
        || crate::welcome::is_open()
}

fn updates() -> Updates {
    with_app(|a| a.config.general.updates()).unwrap_or(Updates::Off)
}

/// Closes every Beckon panel and menu that is open (start menu, cursor menu,
/// mixer, notifications, folder lists, tray, right-click menus) and lets the
/// bars they held up slide away. False if nothing was open.
fn close_panels() -> bool {
    if !panel_open() {
        return false;
    }
    tracing::debug!("Windows key: closing Beckon panels");
    crate::popup::cancel();
    crate::start::hide();
    crate::menu::hide();
    crate::mixer::close();
    crate::notes::close();
    crate::folders::close_all();
    crate::trayui::close_flyout();
    crate::preview::hide();
    crate::bar::retract_all();
    true
}

fn open_pending_menu() {
    if let Some((section, at, main)) = PENDING_MENU.with(|p| p.take()) {
        if let Some(cfg) = PENDING_CFG.with(|p| p.borrow_mut().take()) {
            crate::menu::toggle(section, at, &cfg, main);
        }
    }
    if let Some(at) = PENDING_MIXER.with(|p| p.take()) {
        crate::bar::open_mixer(at);
    }
    if let Some(theme) = PENDING_NOTES.with(|p| p.take()) {
        crate::qnotes::toggle(theme);
    }
    if let Some((at, main)) = PENDING_START.with(|p| p.take()) {
        if let Some(cfg) = PENDING_CFG.with(|p| p.borrow_mut().take()) {
            crate::start::toggle(at, &cfg, main);
            if let Some(c) = PENDING_TYPED.with(|p| p.take()) {
                crate::start::type_char(c);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = wndproc_inner(hwnd, msg, wparam, lparam);
    open_pending_menu();
    run_pending_overlay();
    result
}

unsafe fn wndproc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam.0 as i32 == crate::shell::HOTKEY_EXPLORER => {
            crate::shell::leave(hwnd, true);
            LRESULT(0)
        }
        crate::desktop::WM_BECKON_DESKTOP_GONE => {
            crate::desktop::gone(wparam.0 as u32, hwnd);
            LRESULT(0)
        }
        WM_BECKON_STARTUP_APPS => {
            crate::settings::open_startup();
            LRESULT(0)
        }
        WM_BECKON_SHELL_SET => {
            crate::settings::on_config_changed();
            LRESULT(0)
        }
        WM_BECKON_REPORT => {
            crate::report::on_request(wparam, lparam);
            LRESULT(0)
        }
        crate::shell::WM_BECKON_SHELL_EXIT => {
            crate::shell::leave(hwnd, wparam.0 != 0);
            LRESULT(0)
        }
        crate::shellkeys::WM_BECKON_SHELLKEY => {
            match crate::shellkeys::ShellKey::from_wparam(wparam.0) {
                Some(crate::shellkeys::ShellKey::PowerMenu) => {
                    let pt = cursor_pos();
                    with_app(|a| a.perform(Action::Menu(MenuSection::Full), Some(pt)));
                }
                Some(k) => crate::shellkeys::perform(k),
                None => {}
            }
            LRESULT(0)
        }
        crate::appbars::WM_BECKON_WORK_AREA => {
            crate::appbars::update_work_area();
            LRESULT(0)
        }
        crate::audiowatch::WM_BECKON_AUDIO => {
            crate::audiowatch::on_message();
            crate::osd::poll();
            crate::bar::on_audio_changed();
            // An app that just opened its sound gets its rule now.
            let _probe = crate::stats::probe("app rules");
            crate::apprules::tick();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == crate::audiowatch::TIMER_LISTEN => {
            crate::audiowatch::listen();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRIM => {
            let _ = KillTimer(Some(hwnd), TIMER_TRIM);
            trim_memory();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TOASTS => {
            let _probe = crate::stats::probe("shell toasts tick");
            let next = crate::toasts::tick(hwnd);
            let _ = SetTimer(Some(hwnd), TIMER_TOASTS, next, None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SHELL => {
            let _probe = crate::stats::probe("shell appbars tick");
            crate::appbars::tick();
            LRESULT(0)
        }
        WM_HOTKEY => {
            let action =
                with_app(|a| a.hotkeys.action_for(wparam.0 as i32)).unwrap_or(Action::None);
            with_app(|a| a.perform(action, None));
            LRESULT(0)
        }
        WM_BECKON_ACTION => {
            let action = Action::from_wparam(wparam.0);
            // The Windows key toggles: with anything of Beckon's open, it closes
            // it all instead of opening the start menu.
            if action == Action::StartFromKey && close_panels() {
                return LRESULT(0);
            }
            let at = (lparam.0 != 0).then(|| unpack_point(lparam));
            with_app(|a| a.perform(action, at));
            LRESULT(0)
        }
        crate::winkey::WM_BECKON_WINKEY => {
            use crate::winkey::Shortcut;
            let Some(sc) = Shortcut::from_wparam(wparam.0) else {
                return LRESULT(0);
            };
            let pt = cursor_pos();
            match sc {
                Shortcut::QuickSettings => {
                    // The menu toggles itself closed when quick settings is up.
                    let was_open = crate::menu::is_visible();
                    with_app(|a| a.perform(Action::Menu(MenuSection::QuickSettings), Some(pt)));
                    if was_open {
                        crate::bar::retract_all();
                    }
                }
                Shortcut::Clipboard => {
                    with_app(|a| a.perform(Action::Menu(MenuSection::Clipboard), Some(pt)));
                }
                Shortcut::Search => {
                    if !crate::start::is_visible() {
                        with_app(|a| a.perform(Action::StartFromKey, Some(pt)));
                    }
                }
                // Win+N / Win+B with their panel open: close it (and the bar).
                Shortcut::Notifications if crate::notes::is_open() => {
                    crate::notes::close();
                    crate::bar::retract_all();
                }
                Shortcut::Tray if crate::trayui::flyout_open() => {
                    crate::trayui::close_flyout();
                    crate::bar::retract_all();
                }
                other => crate::bar::shortcut(other, lparam.0 as usize, pt),
            }
            LRESULT(0)
        }
        crate::alttab::WM_BECKON_ALTTAB => {
            if let Some(op) = crate::alttab::Op::from_wparam(wparam.0) {
                crate::alttab::handle(op, lparam.0);
            }
            LRESULT(0)
        }
        crate::winkey::WM_BECKON_VOLKEY => {
            crate::osd::key(match wparam.0 {
                0 => crate::osd::Key::Up,
                1 => crate::osd::Key::Down,
                _ => crate::osd::Key::Mute,
            });
            LRESULT(0)
        }
        crate::winkey::WM_BECKON_TYPED => {
            if let Some(c) = crate::winkey::typed(wparam, lparam) {
                if crate::start::is_visible() {
                    crate::start::type_char(c);
                } else {
                    let pt = crate::util::pointer();
                    PENDING_TYPED.with(|p| p.set(Some(c)));
                    with_app(|a| a.perform(Action::StartFromKey, Some(pt)));
                }
            }
            LRESULT(0)
        }
        crate::winkey::WM_BECKON_TYPING => {
            crate::bar::typed();
            LRESULT(0)
        }
        WM_BECKON_CONFIG_CHANGED => {
            // Editors often write a file in several steps; wait until it settles.
            let _ = SetTimer(Some(hwnd), TIMER_CONFIG_DEBOUNCE, 250, None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CONFIG_DEBOUNCE => {
            let _ = KillTimer(Some(hwnd), TIMER_CONFIG_DEBOUNCE);
            with_app(|a| a.reload_config());
            LRESULT(0)
        }
        crate::system::WM_BECKON_BRIGHTNESS => {
            crate::menu::on_brightness();
            LRESULT(0)
        }
        crate::apps::WM_BECKON_APPS_READY => {
            crate::menu::on_apps_ready();
            crate::start::on_apps_ready();
            LRESULT(0)
        }
        crate::icons::WM_BECKON_ICONS_READY => {
            // Icons arrive in bursts (a menu opening): one repaint for the lot.
            unsafe {
                let _ = SetTimer(Some(hwnd), TIMER_ICONS, 30, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ICONS => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ICONS);
            }
            match crate::icons::take_ready() {
                Some(true) => {
                    crate::bar::repaint_all();
                    crate::preview::repaint();
                    crate::menu::repaint_if_visible();
                    crate::start::repaint_if_visible();
                    crate::mixer::paint();
                    crate::folders::icons_ready();
                    crate::popup::repaint_all();
                    crate::alttab::repaint();
                }
                Some(false) => {}
                // The icon cache is in use further up the stack: shortly.
                None => unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_ICONS, 250, None);
                },
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UPDATE_CHECK => {
            if updates() != Updates::Off {
                crate::update::check(hwnd, false);
            }
            LRESULT(0)
        }
        crate::update::WM_BECKON_UPDATE => {
            crate::bar::repaint_all();
            crate::settings::on_config_changed();
            crate::update::go_on(hwnd, updates(), wparam, TIMER_UPDATE_WAITS);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UPDATE_WAITS => {
            crate::update::go_on(hwnd, updates(), WPARAM(0), TIMER_UPDATE_WAITS);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UPDATE_TALK => {
            let undecided = || with_app(|a| a.config.general.updates_undecided()) == Some(true);
            // One after the other, each once the one before is read.
            let more = || crate::good::has_to_talk() || crate::update::has_to_talk(undecided());
            let more = more() && {
                if crate::update::someone_to_tell() {
                    if crate::good::has_to_talk() {
                        crate::good::talk();
                    } else {
                        crate::update::talk();
                    }
                }
                more()
            };
            if more {
                let _ = SetTimer(Some(hwnd), TIMER_UPDATE_TALK, 15_000, None);
            } else {
                let _ = KillTimer(Some(hwnd), TIMER_UPDATE_TALK);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRIAL => {
            let _ = KillTimer(Some(hwnd), TIMER_TRIAL);
            crate::trial::passed();
            LRESULT(0)
        }
        crate::bt::WM_BECKON_BATTERIES => {
            batteries_changed();
            crate::mixer::paint();
            LRESULT(0)
        }
        crate::wifi::WM_BECKON_WIFI => {
            wifi_changed();
            LRESULT(0)
        }
        crate::media::WM_BECKON_MEDIA => {
            crate::bar::repaint_all();
            crate::menu::on_media();
            crate::start::repaint_if_visible();
            LRESULT(0)
        }
        crate::winlist::WM_BECKON_WINDOWS_DIRTY => {
            if wparam.0 != crate::winlist::TITLES_ONLY {
                LIST_DIRTY.with(|d| d.set(true));
            }
            // Window events come in bursts; refresh once per burst. Each one
            // starts the wait again, but a steady stream of them can't put
            // the refresh off for more than 100 ms.
            let since = DIRTY_SINCE.with(|d| d.get());
            if since.is_none_or(|t| t.elapsed() < std::time::Duration::from_millis(100)) {
                DIRTY_SINCE.with(|d| d.set(Some(since.unwrap_or_else(std::time::Instant::now))));
                let _ = SetTimer(Some(hwnd), TIMER_WINDOWS_DEBOUNCE, 30, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_WINDOWS_DEBOUNCE => {
            let _probe = crate::stats::probe("window list refresh");
            let _ = KillTimer(Some(hwnd), TIMER_WINDOWS_DEBOUNCE);
            DIRTY_SINCE.with(|d| d.set(None));
            let mut changed = false;
            if !LIST_DIRTY.with(|d| d.replace(false)) {
                let titles = crate::winlist::refresh_titles();
                if titles != crate::winlist::Titles::More {
                    if crate::winlist::take_icon_dropped() {
                        crate::bar::repaint_all();
                    } else if titles == crate::winlist::Titles::Changed {
                        crate::bar::titles_changed();
                    }
                    crate::startwin::check();
                    return LRESULT(0);
                }
                changed = true;
            }
            if crate::tray::prune() {
                crate::bar::repaint_all();
            }
            if crate::shell::active() {
                crate::shell::hide_minimized();
            }
            let icons = crate::winlist::take_icon_dropped();
            if crate::winlist::refresh() || icons || changed {
                crate::aimp::check();
                let alive: Vec<HWND> = crate::winlist::windows().iter().map(|w| w.hwnd).collect();
                crate::icons::retain(&alive);
                crate::appgroup::retain_windows(&alive);
                crate::snapshot::prune();
                crate::bar::repaint_all();
                crate::menu::windows_changed();
            }
            crate::shellkeys::windows_changed();
            crate::zoned::windows_changed();
            crate::badges::windows_changed();
            crate::startwin::check();
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            crate::clipboard::on_update(hwnd);
            LRESULT(0)
        }
        crate::folders::WM_BECKON_FOLDER_LISTED => {
            crate::folders::listed();
            LRESULT(0)
        }
        crate::clipboard::WM_BECKON_CLIP_READY => {
            crate::clipboard::take_read();
            LRESULT(0)
        }
        crate::notify::WM_BECKON_NOTES => {
            let _probe = crate::stats::probe("notifications arrived");
            if crate::notes::on_notes() {
                crate::bar::repaint_all();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_STATS => {
            crate::stats::log_memory();
            util::set_lazy_timer(hwnd, TIMER_STATS, 30 * 60_000);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_APP_RULES => {
            let _probe = crate::stats::probe("app rules");
            crate::apprules::tick();
            // With live audio notifications the rules run when a session
            // appears (WM_BECKON_AUDIO); the timer is only a safety net then.
            let ms = if crate::audiowatch::live() {
                60_000
            } else {
                2000
            };
            util::set_lazy_timer(hwnd, TIMER_APP_RULES, ms);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_NOTES_POLL => {
            // As the shell, TIMER_TOASTS asks often enough.
            if !crate::toasts::needed() {
                crate::notes::poll(hwnd);
            }
            LRESULT(0)
        }
        crate::privacy::WM_BECKON_PRIVACY => {
            if crate::privacy::take_changed() {
                crate::bar::repaint_all();
            }
            LRESULT(0)
        }
        crate::tray::WM_BECKON_TRAY_CHANGED => {
            TRAY_DIRTY.with(|d| d.set(d.get() | wparam.0));
            let _ = SetTimer(Some(hwnd), TIMER_TRAY_DEBOUNCE, 40, None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_DEBOUNCE => {
            let _probe = crate::stats::probe("tray repaint");
            let _ = KillTimer(Some(hwnd), TIMER_TRAY_DEBOUNCE);
            let dirty = TRAY_DIRTY.with(|d| d.replace(0));
            if dirty & crate::tray::CHANGED_BAR != 0 {
                crate::bar::tray_changed();
            }
            if dirty & crate::tray::CHANGED_FLYOUT != 0 {
                crate::trayui::refresh_flyout();
            }
            LRESULT(0)
        }
        WM_BECKON_REBUILD | WM_DISPLAYCHANGE => {
            crate::trail::note("monitors, scale or graphics changed");
            // Monitors or DPI changed, or the GPU was reset. Several of these can
            // arrive together; rebuild once things settle.
            let _ = SetTimer(Some(hwnd), TIMER_REBUILD_DEBOUNCE, 300, None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_REBUILD_DEBOUNCE => {
            if crate::bar::busy() {
                // A nested message loop inside a bar call: rebuilding now would
                // take the bar list out from under it. Keep the timer and retry.
                let _ = SetTimer(Some(hwnd), TIMER_REBUILD_DEBOUNCE, 50, None);
                return LRESULT(0);
            }
            let _ = KillTimer(Some(hwnd), TIMER_REBUILD_DEBOUNCE);
            crate::zones::monitors_changed();
            crate::zoned::zones_changed();
            crate::theme::apply_menu_mode();
            with_app(|a| a.apply_bars());
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // SPI_SETMINIMIZEDMETRICS from someone else (Explorer) in shell mode.
            if wparam.0 == 0x002C && crate::shell::active() {
                crate::shell::hide_minimized();
            }
            if wparam.0 == SPI_SETWORKAREA.0 as usize {
                crate::zoned::zones_changed();
            }
            // SPI_SETDESKWALLPAPER: a new wallpaper can mean a new accent colour.
            if wparam.0 == 0x0014
                && with_app(|a| a.config.theme.accent.eq_ignore_ascii_case("wallpaper"))
                    .unwrap_or(false)
            {
                let _ = SetTimer(Some(hwnd), TIMER_REBUILD_DEBOUNCE, 500, None);
            }
            if wparam.0 == SPI_SETCLIENTAREAANIMATION.0 as usize {
                if let Some(mode) = with_app(|a| a.config.general.animations) {
                    crate::anim::set(mode);
                }
            }
            // Windows' text size comes without a name of its own.
            let _ = with_app(|a| {
                let now = crate::render::text_scale_for(a.config.general.text_scale);
                if now != crate::render::text_scale() {
                    a.apply_all();
                }
            });
            if lparam.0 != 0 {
                let area = PCWSTR(lparam.0 as *const u16)
                    .to_string()
                    .unwrap_or_default();
                if area == "ImmersiveColorSet" {
                    // Light/dark, accent or transparency changed. Transparency decides
                    // whether bars get a blur backdrop, so rebuild rather than repaint.
                    let _ = SetTimer(Some(hwnd), TIMER_REBUILD_DEBOUNCE, 300, None);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_BECKON_TASKBAR_SHOWN => {
            crate::trail::note("the Windows taskbar showed itself");
            if with_app(|a| a.wants_taskbar_hidden() && a.state.taskbar_hidden).unwrap_or(false) {
                taskbar::rehide();
            }
            LRESULT(0)
        }
        WM_BECKON_PAUSE => {
            // Sent by `beckon --restore`. As the shell there is no Windows
            // taskbar to give back: hand the shell back to Explorer instead.
            if crate::shell::active() {
                tracing::info!("restore from command line: leaving the shell");
                crate::shell::leave(hwnd, false);
                return LRESULT(1);
            }
            // Pause as the escape hatch does, so the tray, app badges and the
            // volume pop-up go back to Explorer along with the taskbar.
            with_app(|a| {
                a.paused = true;
                a.register_inputs();
                a.apply_all();
                tracing::info!("paused from command line");
            });
            LRESULT(1)
        }
        WM_BECKON_QUIT | WM_CLOSE => {
            let for_update = msg == WM_BECKON_QUIT && wparam.0 == QUIT_FOR_UPDATE;
            if for_update {
                tracing::info!("quitting for an update");
            }
            if crate::shell::active() && !crate::shell::leaving() && !for_update {
                // Quitting the shell hands it back to Explorer.
                crate::shell::leave(hwnd, false);
                return LRESULT(0);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HOOK_WATCH => {
            with_app(|a| a.watch_hooks());
            LRESULT(0)
        }
        // Unlocked, or awake again: key releases on the lock screen never
        // reached the keyboard hook.
        WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_UNLOCK => {
            crate::trail::note("PC unlocked");
            keys_forgotten();
            LRESULT(0)
        }
        WM_POWERBROADCAST
            if matches!(
                wparam.0 as u32,
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND
            ) =>
        {
            crate::trail::note("PC woke up");
            if crate::battery::refresh_pc() {
                batteries_changed();
            }
            keys_forgotten();
            LRESULT(1)
        }
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_POWERSETTINGCHANGE => {
            let change = (lparam.0 as *const POWERBROADCAST_SETTING).as_ref();
            if change.is_some_and(|c| c.PowerSetting == GUID_CONSOLE_DISPLAY_STATE) {
                // 0 is off; 2, dimmed, is still on.
                crate::wifi::screen_on(change.is_some_and(|c| c.Data[0] != 0));
            } else if crate::battery::refresh_pc() {
                batteries_changed();
            }
            LRESULT(1)
        }
        // The PC's own battery: its level, or the charger.
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMPOWERSTATUSCHANGE => {
            if crate::battery::refresh_pc() {
                batteries_changed();
            }
            LRESULT(1)
        }
        WM_ENDSESSION if wparam.0 != 0 => {
            with_app(|a| a.shutdown());
            LRESULT(0)
        }
        WM_DESTROY => {
            with_app(|a| a.shutdown());
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let shell_hook = crate::shell::shell_hook_msg();
            if shell_hook != 0 && msg == shell_hook {
                let handled =
                    crate::shellkeys::on_shell_hook((wparam.0 & 0xFFFF_FFFF) as u32, lparam);
                return LRESULT(handled as isize);
            }
            let is_game = IS_GAME_MSG.with(|c| c.get());
            if is_game != 0 && msg == is_game {
                let window = HWND(wparam.0 as *mut _);
                return LRESULT(crate::gamemode::answer_is_game(window));
            }
            let created = TASKBAR_CREATED_MSG.with(|c| c.get());
            if created != 0 && msg == created {
                if recent_self_broadcast() {
                    // Our own request for apps to re-add tray icons.
                    return LRESULT(0);
                }
                // Explorer restarted and rebuilt its taskbar: hide it again.
                // The auto-hide saved earlier stays: the new taskbar reports the
                // auto-hide Beckon set, not the user's own.
                tracing::info!("Explorer recreated the taskbar");
                with_app(|a| {
                    // The old watch belonged to the Explorer that is gone: a
                    // taskbar shown again later would have stayed up.
                    if !a.show_hook.is_invalid() {
                        let _ = UnhookWinEvent(a.show_hook);
                    }
                    a.show_hook = watch_taskbar();
                    a.apply_all();
                });
                // Apps re-add their tray icons now; make sure ours is the window they find.
                if crate::tray::is_running() {
                    crate::tray::raise();
                    note_self_broadcast();
                    taskbar::broadcast_taskbar_created();
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

/// Fires when any window is shown; we only care about Explorer's taskbar windows.
unsafe extern "system" fn show_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object == OBJID_WINDOW.0 && taskbar::is_taskbar_window(hwnd) {
        let main = util::isize_to_hwnd(MAIN_HWND.with(|c| c.get()));
        crate::util::post(main, WM_BECKON_TASKBAR_SHOWN, 0, 0);
    }
}

/// Watches Explorer's taskbar windows being shown again. The watch is tied
/// to the Explorer process of the moment. Without Explorer (shell mode) there
/// is nothing to watch, and pid 0 would mean every process.
fn watch_taskbar() -> HWINEVENTHOOK {
    let explorer = explorer_pid();
    if explorer == 0 {
        return HWINEVENTHOOK::default();
    }
    unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(show_proc),
            explorer,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    }
}

fn explorer_pid() -> u32 {
    taskbar::taskbar_windows()
        .first()
        .map_or(0, |h| util::pid_of(*h))
}

/// Watches the config folder on a background thread and pokes the UI thread on change.
fn spawn_config_watcher(hwnd: HWND) {
    let target = util::hwnd_to_isize(hwnd);
    let dir = crate::paths::config_dir();
    std::thread::Builder::new()
        .name("config-watch".into())
        .spawn(move || unsafe {
            let wdir = util::wide(&dir.to_string_lossy());
            let handle = match FindFirstChangeNotificationW(
                util::pcwstr(&wdir),
                false,
                FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME,
            ) {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("config hot reload unavailable: {e}");
                    return;
                }
            };
            loop {
                if WaitForSingleObject(handle, INFINITE)
                    != windows::Win32::Foundation::WAIT_OBJECT_0
                {
                    break;
                }
                let target = util::isize_to_hwnd(target);
                if PostMessageW(Some(target), WM_BECKON_CONFIG_CHANGED, WPARAM(0), LPARAM(0))
                    .is_err()
                {
                    break; // main window gone
                }
                if FindNextChangeNotification(handle).is_err() {
                    break;
                }
            }
            let _ = FindCloseChangeNotification(handle);
        })
        .ok();
}

struct Mutex(HANDLE);
impl Drop for Mutex {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn single_instance() -> Option<Mutex> {
    unsafe {
        let h = CreateMutexW(None, true, w!("Local\\Beckon.Instance")).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(h);
            return None;
        }
        Some(Mutex(h))
    }
}

fn create_main_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = util::wide(util::MAIN_CLASS);
        util::register_class(util::MAIN_CLASS, Some(wndproc), Default::default())?;
        // A real (hidden) top-level window, not message-only: it must receive
        // broadcasts such as TaskbarCreated and WM_ENDSESSION.
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            util::pcwstr(&class),
            w!("Beckon"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

/// Runs Beckon until it is asked to quit.
pub fn run() -> Result<(), String> {
    let Some(_instance) = single_instance() else {
        tracing::info!("Beckon is already running");
        return Ok(());
    };

    // Startup safety net: a previous run left the taskbar hidden (power cut, kill -9).
    let first = !crate::paths::state_file().exists();
    State::note_new_user();
    let mut state = State::load();
    crate::bar::wait_for_pointer(state.new_here);
    // As the shell there is no Explorer taskbar; the flag stays for when
    // Explorer and the taskbar Beckon come back.
    if state.taskbar_hidden && !crate::shell::active() {
        tracing::warn!("taskbar was left hidden by a previous run; restoring first");
        taskbar::restore(&mut state);
    }
    if !state.clean_exit {
        // The last Beckon did not exit by itself (crash, kill, power loss).
        crate::preview::end_stale_peek();
    }
    State::change(|s| {
        s.started(first);
        state = s.clone();
    });

    crate::crash::install();
    // COM is needed for icon decoding (WIC).
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
    }

    crate::good::keep_from_now_on();
    crate::zones::load();
    crate::theme::apply_menu_mode();
    let config = Config::load_usable();

    crate::stats::mark("config loaded");
    crate::install::apply_autostart(config.general.start_with_windows);
    let hwnd = create_main_window().map_err(|e| format!("could not create main window: {e}"))?;
    MAIN_HWND.with(|c| c.set(util::hwnd_to_isize(hwnd)));
    crate::stats::mark("main window");
    // First of all, so that it also sees a crash or a hang while starting.
    crate::guard::start(util::hwnd_to_isize(hwnd));
    if crate::shell::active() {
        crate::shell::setup(hwnd);
        unsafe {
            // Full-screen changes are seen through focus and window-move
            // events (winlist); this check is only a safety net.
            util::set_lazy_timer(hwnd, TIMER_SHELL, 10_000);
            let _ = SetTimer(Some(hwnd), TIMER_TOASTS, crate::toasts::POLL_MS, None);
        }
    }

    unsafe {
        util::set_lazy_timer(hwnd, TIMER_HOOK_WATCH, HOOK_WATCH_MS);
        // The level of the PC's own battery and the charger, if it has one.
        crate::battery::refresh_pc();
        // And whether the screen is off, when nobody sees the Wi-Fi signal.
        for what in [
            &GUID_BATTERY_PERCENTAGE_REMAINING,
            &GUID_ACDC_POWER_SOURCE,
            &GUID_CONSOLE_DISPLAY_STATE,
        ] {
            let _ =
                RegisterPowerSettingNotification(HANDLE(hwnd.0), what, DEVICE_NOTIFY_WINDOW_HANDLE);
        }
        // Lock and unlock, for the keyboard hook's held keys.
        let _ = windows::Win32::System::RemoteDesktop::WTSRegisterSessionNotification(
            hwnd,
            windows::Win32::System::RemoteDesktop::NOTIFY_FOR_THIS_SESSION,
        );
        let _ = SetTimer(Some(hwnd), TIMER_APP_RULES, 2000, None);
        let _ = SetTimer(Some(hwnd), TIMER_STATS, 60_000, None);
    }

    // With package identity Beckon can read notifications for the bell's badge.
    if crate::notify::has_identity() {
        tracing::info!("running with package identity");
        crate::notes::poll(hwnd);
        util::set_lazy_timer(hwnd, TIMER_NOTES_POLL, 60_000);
    }

    let msg_taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED_MSG.with(|c| c.set(msg_taskbar_created));
    let msg_is_game = unsafe { RegisterWindowMessageW(crate::gamemode::IS_GAME_MESSAGE) };
    IS_GAME_MSG.with(|c| c.set(msg_is_game));
    // Let them through even if Beckon ever runs elevated.
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, msg_taskbar_created, MSGFLT_ALLOW, None);
        let _ = ChangeWindowMessageFilterEx(hwnd, msg_is_game, MSGFLT_ALLOW, None);
    }

    crate::clipboard::listen(hwnd);
    // Before the bars and the volume pop-up, so they can skip polling.
    crate::audiowatch::start(hwnd);
    crate::hooks::start(hwnd);
    let show_hook = watch_taskbar();

    let mut app = App {
        hwnd,
        config,
        state,
        hotkeys: Hotkeys::default(),
        hook_seen: None,
        stamps: FileStamps::read(),
        hook_retry: false,
        hook_blind: false,
        hook_fixed: None,
        show_hook,
        paused: false,
        bars_broken: false,
        profile_names: Vec::new(),
    };
    app.register_inputs();
    crate::stats::mark("hotkeys and hooks");
    app.apply_all();
    crate::stats::mark("bars and tray");
    APP.with(|a| *a.borrow_mut() = Some(app));
    crate::winlist::start(hwnd);
    crate::media::start(hwnd);
    if updates() != Updates::Off {
        crate::update::check(hwnd, false);
    }
    unsafe {
        if crate::trial::active() {
            SetTimer(Some(hwnd), TIMER_TRIAL, crate::trial::PASS_MS, None);
        }
        // Not in the middle of starting up. Also picks up an update that was
        // downloaded before and couldn't be installed at the start.
        SetTimer(Some(hwnd), TIMER_UPDATE_TALK, 20_000, None);
        SetTimer(Some(hwnd), TIMER_UPDATE_WAITS, 60_000, None);
        // Re-check a few times a day; `check` skips it if the last one was under a day ago.
        SetTimer(Some(hwnd), TIMER_UPDATE_CHECK, 6 * 60 * 60 * 1000, None);
    }
    crate::bar::repaint_all();

    spawn_config_watcher(hwnd);
    crate::guard::ready(hwnd);

    unsafe {
        let mut msg = MSG::default();
        crate::stats::mark("ready");
        // Starting up touches a lot once (fonts, icons, apps list): give it
        // back a minute later.
        trim_after(TRIM_AFTER_START_MS);
        if crate::shell::active() {
            crate::shell::signal_ready();
            // signal_ready cleared the unready-starts count on disk; clear this
            // run's copy too, or its next save (e.g. at exit) writes the old
            // count back and a quick restart falls back to Explorer.
            with_app(|a| a.state.shell_unready_starts = 0);
            if crate::shell::run_startup() {
                crate::startup::run_once_per_sign_in();
            }
        }
        if !crate::shell::run_startup() {
            crate::startup::remember_later();
        }
        if State::load().welcome.is_some() {
            crate::welcome::open(hwnd);
        }
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let bill = crate::stats::message_got(&msg);
            if !crate::qnotes::pre_translate(&msg) && !crate::report::window::pre_translate(&msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            crate::stats::message_done(bill);
        }
    }
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}

pub fn find_running() -> Option<HWND> {
    let class = util::wide(util::MAIN_CLASS);
    unsafe {
        FindWindowW(util::pcwstr(&class), PCWSTR::null())
            .ok()
            .filter(|h| !h.is_invalid())
    }
}

/// `beckon --restore`: bring the taskbar back now and pause any running Beckon.
/// A running Beckon does the restore itself, so it cannot race to hide the taskbar again.
pub fn request_restore() {
    let handled = find_running().is_some_and(|h| {
        let mut result = 0usize;
        let sent = unsafe {
            SendMessageTimeoutW(
                h,
                WM_BECKON_PAUSE,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                3000,
                Some(&mut result),
            )
        };
        sent.0 != 0 && result == 1
    });
    if !handled {
        taskbar::restore_from_disk();
    }
    println!("Windows taskbar restored.");
}

fn post_quit(why: usize) -> bool {
    find_running().is_some_and(|h| unsafe {
        PostMessageW(Some(h), WM_BECKON_QUIT, WPARAM(why), LPARAM(0)).is_ok()
    })
}

/// Asks a running Beckon to quit. Returns false if none is running.
pub fn request_quit_quiet() -> bool {
    post_quit(0)
}

/// The updater: asks a running Beckon to exit for the new version. A shell
/// Beckon then exits without bringing Explorer back.
pub fn request_quit_for_update() -> bool {
    post_quit(QUIT_FOR_UPDATE)
}

/// `beckon --quit`: ask a running Beckon to shut down cleanly.
pub fn request_quit() {
    match find_running() {
        Some(h) => {
            crate::util::post(h, WM_BECKON_QUIT, 0, 0);
            println!("Asked Beckon to quit.");
        }
        None => println!("Beckon is not running."),
    }
}

const TRIM_AFTER_START_MS: u32 = 60_000;
const TRIM_AFTER_USE_MS: u32 = 10 * 60_000;

/// A panel closed: when Beckon's panels have been left alone for a while,
/// hidden ones free their drawing buffers and the process gives unused memory
/// back. Not sooner, because the next panel then opens more slowly (it makes
/// its buffers again and Windows fetches Beckon's memory back page by page).
pub fn schedule_trim() {
    trim_after(TRIM_AFTER_USE_MS);
}

fn trim_after(ms: u32) {
    let h = main_hwnd();
    if !h.is_invalid() {
        unsafe {
            let _ = SetTimer(Some(h), TIMER_TRIM, ms, None);
        }
    }
}

fn trim_memory() {
    let _probe = crate::stats::probe("memory trim");
    // Something is open again: its buffers are in use, try again later.
    if crate::start::is_visible() || crate::menu::is_visible() || crate::mixer::is_open() {
        schedule_trim();
        return;
    }
    crate::start::trim();
    crate::menu::trim();
    crate::alttab::trim();
    crate::preview::trim();
    crate::osd::trim();
    crate::toasts::trim();
    crate::card::trim();
    crate::trayui::trim_tip();
    crate::snapshot::prune();
    unsafe {
        use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact, HEAP_FLAGS};
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        if let Ok(heap) = GetProcessHeap() {
            let _ = HeapCompact(heap, HEAP_FLAGS(0));
        }
        // Pages not touched since are written out of the working set; what
        // Beckon still uses comes back on its own.
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
    let m = crate::stats::memory();
    tracing::debug!(
        "memory trimmed: working set {:.1} MB, private {:.1} MB",
        m.working_mb,
        m.private_mb
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_are_blind_only_to_what_they_missed() {
        let before = HookSeen {
            mouse: 5,
            keys: 7,
            pos: (10, 10),
            input: 100,
        };
        let blind = |mouse, keys, pos, input| {
            HookSeen {
                mouse,
                keys,
                pos,
                input,
            }
            .blind_since(&before)
        };
        // Nothing happened, and a hook that saw what happened.
        assert_eq!(blind(5, 7, (10, 10), 100), (false, false));
        assert_eq!(blind(6, 7, (20, 10), 200), (false, false));
        assert_eq!(blind(5, 8, (10, 10), 200), (false, false));
        // The pointer moved past the mouse hook, with and without keys.
        assert_eq!(blind(5, 8, (20, 10), 200), (true, false));
        assert_eq!(blind(5, 7, (20, 10), 200), (true, true));
        // Input that neither saw.
        assert_eq!(blind(5, 7, (10, 10), 200), (false, true));
    }
}
