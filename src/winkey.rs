//! Windows key overrides (on by default, each on its own switch): the Windows
//! key alone opens Beckon's start menu, and Win+N, Win+A, Win+S/Q, Win+1..9,
//! Win+B, Win+T and Win+Alt+D open Beckon's versions. Also: typing on an empty
//! desktop opens the start menu with what you typed.
//!
//! A low-level keyboard hook watches the Windows key. When Beckon takes a
//! press (Win alone, or one of its Win+<key> shortcuts), a harmless unassigned
//! key is injected while Win is down so Windows does not open its Start menu,
//! and the shortcut's own key is kept from Windows. Other Win+<key> shortcuts
//! are untouched.
//!
//! When the desktop itself has focus (not a window, not an icon being
//! renamed, not a menu), a letter or digit typed without Ctrl, Alt or Win is kept from the
//! desktop and sent to Beckon, which opens the start menu with it.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Action, WM_BECKON_ACTION};

/// The main window.
static TARGET: AtomicIsize = AtomicIsize::new(0);
static HOOK_CALLS: AtomicU32 = AtomicU32::new(0);
static HOOK_LIVE: AtomicBool = AtomicBool::new(false);
/// Beckon's Alt+Tab switcher is up (Alt still held).
static ALT_TABBING: AtomicBool = AtomicBool::new(false);

// What only the hook uses, on its own thread (see `hooks`).
thread_local! {
    static WIN_DOWN: Cell<bool> = const { Cell::new(false) };
    static OTHER: Cell<bool> = const { Cell::new(false) };
    static TYPE_DESKTOP: Cell<bool> = const { Cell::new(false) };
    static HIDE_TYPING: Cell<bool> = const { Cell::new(false) };
}

/// Posted to the main window when a letter or digit was typed on the desktop:
/// see `typed`.
pub const WM_BECKON_TYPED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 41;

/// Posted to the main window when a key was typed that may hide a bar. Which
/// key it was is not passed on.
pub const WM_BECKON_TYPING: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 48;

/// Whether the key (or mouse button) is down right now, as Windows sees it.
pub fn key_held(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

/// True when the desktop (Progman/WorkerW) is in front and nothing on it takes
/// letters itself: a name being edited, or a menu, where they choose an entry.
fn desktop_focused() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let class = crate::util::class_name(fg);
        if !crate::gamemode::desktop_class(&class) {
            return false;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gui).is_err() {
            return true;
        }
        let menu = (gui.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0;
        let edit = !gui.hwndFocus.is_invalid() && crate::util::class_name(gui.hwndFocus) == "Edit";
        !menu && !edit
    }
}

/// Whether the key can type a letter or digit on some keyboard layout.
fn may_type(vk: VIRTUAL_KEY) -> bool {
    // Letters, digits, the number pad's digits, and the keys whose meaning
    // is up to the layout.
    matches!(vk.0, 0x41..=0x5A | 0x30..=0x39 | 0x60..=0x69 | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2)
}

/// Whether pressing the key edits text: a character, Space, Enter or Backspace.
fn edits_text(vk: VIRTUAL_KEY) -> bool {
    may_type(vk)
        || matches!(vk, VK_SPACE | VK_RETURN | VK_BACK | VK_PACKET)
        // The number pad's operators and decimal point.
        || matches!(vk.0, 0x6A..=0x6F)
}

/// The character a WM_BECKON_TYPED message is about. For the main thread: Caps
/// Lock is not kept up to date for the hook's.
pub fn typed(wparam: WPARAM, lparam: LPARAM) -> Option<char> {
    let vk = VIRTUAL_KEY((wparam.0 & 0xFFFF) as u16);
    let caps = unsafe { GetKeyState(VK_CAPITAL.0 as i32) } & 1 != 0;
    typed_char(vk, lparam.0 as u32, wparam.0 >> 16 != 0, caps)
}

/// The letter or digit a key types with the keyboard layout of the window in
/// front, or None. Ctrl, Alt and Win are up.
fn typed_char(vk: VIRTUAL_KEY, scan: u32, shift: bool, caps: bool) -> Option<char> {
    if let 0x60..=0x69 = vk.0 {
        return Some(char::from(b'0' + (vk.0 - 0x60) as u8));
    }
    let mut keys = [0u8; 256];
    if shift {
        keys[VK_SHIFT.0 as usize] = 0x80;
    }
    if caps {
        keys[VK_CAPITAL.0 as usize] = 1;
    }
    let mut buf = [0u16; 8];
    let n = unsafe {
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None));
        // 4: leave the keyboard's state (a waiting accent) alone.
        ToUnicodeEx(vk.0 as u32, scan, &keys, &mut buf, 4, Some(layout))
    };
    // Negative: a dead key (an accent waiting for its letter).
    let typed = String::from_utf16(buf.get(..usize::try_from(n).ok()?)?).ok()?;
    let mut chars = typed.chars();
    let c = chars.next().filter(|c| c.is_alphanumeric())?;
    chars.next().is_none().then_some(c)
}

pub struct WinKeyHook(HHOOK);

/// VK 0xE8 is unassigned; pressing it cancels the Start menu like any other key.
const MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

pub fn send_mask() {
    let make = |up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: MASK_KEY,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: crate::mouse::BECKON_INPUT_TAG,
            },
        },
    };
    unsafe {
        SendInput(
            &[make(false), make(true)],
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// What a Windows key shortcut asks Beckon to do; posted to the main window
/// as WM_BECKON_WINKEY with this in wParam (and a number in lParam for Win+1..9).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shortcut {
    Notifications = 1,
    QuickSettings = 2,
    Search = 3,
    Number = 4,
    Tray = 5,
    TaskStep = 6,
    TaskCommit = 7,
    Calendar = 8,
    Clipboard = 9,
}

impl Shortcut {
    pub fn from_wparam(v: usize) -> Option<Shortcut> {
        Some(match v {
            1 => Shortcut::Notifications,
            2 => Shortcut::QuickSettings,
            3 => Shortcut::Search,
            4 => Shortcut::Number,
            5 => Shortcut::Tray,
            6 => Shortcut::TaskStep,
            7 => Shortcut::TaskCommit,
            8 => Shortcut::Calendar,
            9 => Shortcut::Clipboard,
            _ => return None,
        })
    }
}

pub const WM_BECKON_WINKEY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 44;

/// Which shortcuts are on (see `config::WindowsShortcuts`).
#[derive(Clone, Copy, Default)]
pub struct Overrides {
    pub start: bool,
    pub notifications: bool,
    pub quick_settings: bool,
    pub search: bool,
    pub numbers: bool,
    pub tray: bool,
    pub tasks: bool,
    pub calendar: bool,
    pub clipboard: bool,
    pub alt_tab: bool,
    /// Volume keys go to Beckon's pop-up.
    pub volume: bool,
    /// Beckon is the shell: it also answers the Win+ keys Explorer would.
    pub shell: bool,
}

/// Posted to the main window for a volume key: 0 up, 1 down, 2 mute.
pub const WM_BECKON_VOLKEY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 47;

impl Overrides {
    pub fn from_config(c: &crate::config::WindowsShortcuts) -> Overrides {
        Overrides {
            start: c.start,
            notifications: c.notifications,
            quick_settings: c.quick_settings,
            search: c.search,
            numbers: c.numbers,
            tray: c.tray,
            tasks: c.tasks,
            calendar: c.calendar,
            clipboard: c.clipboard,
            alt_tab: c.alt_tab,
            // Without Explorer nobody else answers the volume keys.
            volume: c.volume_osd || crate::shell::active(),
            shell: crate::shell::active(),
        }
    }

    pub fn any(&self) -> bool {
        self.start
            || self.notifications
            || self.quick_settings
            || self.search
            || self.numbers
            || self.tray
            || self.tasks
            || self.calendar
            || self.clipboard
            || self.alt_tab
            || self.volume
            || self.shell
    }
}

thread_local! {
    static OVERRIDES: Cell<Overrides> = const { Cell::new(Overrides {
        start: false, notifications: false, quick_settings: false, search: false,
        numbers: false, tray: false, tasks: false, calendar: false, clipboard: false,
        alt_tab: false, volume: false, shell: false,
    }) };
    /// Shift was pressed during Alt+Tab and kept from apps (its release is kept too).
    static TAB_SHIFT: Cell<bool> = const { Cell::new(false) };
    /// The key of a Win+<key> shortcut Beckon took, so its release is kept from Windows too.
    static SWALLOWED: Cell<u16> = const { Cell::new(0) };
    /// When it was last reported down (tick count).
    static SWALLOWED_AT: Cell<u32> = const { Cell::new(0) };
    /// Win+T was pressed during this Windows key press; releasing Win switches.
    static STEPPING: Cell<bool> = const { Cell::new(false) };
}

/// The shortcut for `vk` pressed with the Windows key, if Beckon takes it.
fn shortcut_for(vk: VIRTUAL_KEY, o: &Overrides) -> Option<(Shortcut, isize)> {
    let ctrl = key_held(VK_CONTROL);
    let shift = key_held(VK_SHIFT);
    let alt = key_held(VK_MENU);
    if ctrl || shift {
        // Win+Shift+S (snipping), Win+Ctrl+D (new desktop) and the like stay with Windows.
        return None;
    }
    if alt {
        return (vk.0 == b'D' as u16 && o.calendar).then_some((Shortcut::Calendar, 0));
    }
    match vk.0 {
        0x4E if o.notifications => Some((Shortcut::Notifications, 0)), // N
        0x41 if o.quick_settings => Some((Shortcut::QuickSettings, 0)), // A
        0x53 | 0x51 if o.search => Some((Shortcut::Search, 0)),        // S, Q
        0x31..=0x39 if o.numbers => Some((Shortcut::Number, (vk.0 - 0x31) as isize)),
        0x42 if o.tray => Some((Shortcut::Tray, 0)), // B
        0x54 if o.tasks => Some((Shortcut::TaskStep, 0)), // T
        0x56 if o.clipboard => Some((Shortcut::Clipboard, 0)), // V
        _ => None,
    }
}

/// The switcher closed by itself (mouse click, nothing to show): stop
/// treating keys as Alt+Tab keys.
pub fn end_alt_tab() {
    ALT_TABBING.store(false, Relaxed);
}

fn is_alt(vk: VIRTUAL_KEY) -> bool {
    vk == VK_MENU || vk == VK_LMENU || vk == VK_RMENU
}

/// Alt+Tab handling. Returns Some to keep the key from Windows and apps.
fn alt_tab_key(vk: VIRTUAL_KEY, down: bool) -> Option<LRESULT> {
    use crate::alttab::{Op, WM_BECKON_ALTTAB};
    let mut tabbing = ALT_TABBING.load(Relaxed);
    if tabbing && !is_alt(vk) && !key_held(VK_MENU) {
        // Alt was released where the hook couldn't see it (e.g. the secure
        // desktop): end the switcher instead of swallowing keys system-wide.
        ALT_TABBING.store(false, Relaxed);
        TAB_SHIFT.with(|c| c.set(false));
        post(WM_BECKON_ALTTAB, Op::Cancel as usize, 0);
        tabbing = false;
    }
    if !tabbing {
        // A Shift swallowed in an earlier session must not count in this one.
        TAB_SHIFT.with(|c| c.set(false));
    }
    let shift = key_held(VK_SHIFT) || TAB_SHIFT.with(|c| c.get());
    if vk == VK_TAB {
        if down
            && key_held(VK_MENU)
            && !key_held(VK_CONTROL)
            && !key_held(VK_LWIN)
            && !key_held(VK_RWIN)
            && !WIN_DOWN.with(|c| c.get())
        {
            if !tabbing {
                // A full-screen game keeps Windows' own Alt+Tab when game mode is on.
                let fg = unsafe { GetForegroundWindow() };
                let mon = unsafe {
                    windows::Win32::Graphics::Gdi::MonitorFromWindow(
                        fg,
                        windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
                    )
                };
                if !fg.is_invalid() && crate::gamemode::active_on(mon) {
                    return None;
                }
                ALT_TABBING.store(true, Relaxed);
                // Keeps the app from entering its menu bar mode when Alt is released.
                send_mask();
            }
            post(WM_BECKON_ALTTAB, Op::Step as usize, shift as isize);
            return Some(LRESULT(1));
        }
        return tabbing.then_some(LRESULT(1));
    }
    if !tabbing {
        return None;
    }
    if is_alt(vk) {
        if !down {
            ALT_TABBING.store(false, Relaxed);
            TAB_SHIFT.with(|c| c.set(false));
            post(WM_BECKON_ALTTAB, Op::Commit as usize, 0);
        }
        return None;
    }
    if vk == VK_SHIFT || vk == VK_LSHIFT || vk == VK_RSHIFT {
        if down {
            if !key_held(VK_SHIFT) {
                TAB_SHIFT.with(|c| c.set(true));
                return Some(LRESULT(1));
            }
            return None;
        }
        if TAB_SHIFT.with(|c| c.replace(false)) {
            return Some(LRESULT(1));
        }
        return None;
    }
    let op = match vk {
        VK_ESCAPE => Some((Op::Cancel, 0)),
        VK_LEFT => Some((Op::Move, 0)),
        VK_RIGHT => Some((Op::Move, 1)),
        VK_UP => Some((Op::Move, 2)),
        VK_DOWN => Some((Op::Move, 3)),
        VK_DELETE => Some((Op::CloseSelected, 0)),
        VK_RETURN => Some((Op::Commit, 0)),
        VIRTUAL_KEY(0x44) => Some((Op::ToggleDesktops, 0)), // D
        _ => None,
    };
    let (op, arg) = op?;
    if down {
        if matches!(op, Op::Cancel | Op::Commit) {
            ALT_TABBING.store(false, Relaxed);
            TAB_SHIFT.with(|c| c.set(false));
            // Its release comes after tabbing ended: keep that from apps too.
            swallow(vk);
        }
        post(WM_BECKON_ALTTAB, op as usize, arg);
    }
    Some(LRESULT(1))
}

/// Keyboards repeat a held key within a second at the slowest setting.
const REPEAT_MS: u32 = 1100;

/// Shortcuts that go on while their key is held: stepping through the tasks
/// (Win+T) and moving windows (Win+Arrows).
fn may_repeat(vk: VIRTUAL_KEY) -> bool {
    vk.0 == b'T' as u16 || matches!(vk, VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN)
}

/// Beckon took this key press: its repeats and its release are its own too.
fn swallow(vk: VIRTUAL_KEY) {
    SWALLOWED.with(|c| c.set(vk.0));
    let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount() };
    SWALLOWED_AT.with(|c| c.set(now));
}

/// The Win key is no longer held, though its release was never seen.
fn win_lost() {
    WIN_DOWN.with(|c| c.set(false));
    OTHER.with(|c| c.set(false));
    if STEPPING.with(|c| c.replace(false)) {
        post(WM_BECKON_WINKEY, Shortcut::TaskCommit as usize, 0);
    }
}

/// Forgets held keys. Called when the session is unlocked or the PC wakes:
/// releases that happened on the lock screen never reach the hook. On the
/// hook's thread (`hooks::forget_keys` gets it there).
pub fn reset_held() {
    if WIN_DOWN.with(|c| c.get()) && !key_held(VK_LWIN) && !key_held(VK_RWIN) {
        win_lost();
    }
    SWALLOWED.with(|c| c.set(0));
    if ALT_TABBING.load(Relaxed) && !key_held(VK_MENU) {
        ALT_TABBING.store(false, Relaxed);
        TAB_SHIFT.with(|c| c.set(false));
        post(
            crate::alttab::WM_BECKON_ALTTAB,
            crate::alttab::Op::Cancel as usize,
            0,
        );
    }
}

/// How many times the keyboard hook has run (for the hook watchdog).
pub fn hook_calls() -> u32 {
    HOOK_CALLS.load(Relaxed)
}

/// True while the keyboard hook is installed.
pub fn hook_live() -> bool {
    HOOK_LIVE.load(Relaxed)
}

/// The window that gets what the hook sees.
pub fn set_target(main: HWND) {
    TARGET.store(main.0 as isize, Relaxed);
}

fn post(msg: u32, w: usize, l: isize) {
    let target = crate::util::isize_to_hwnd(TARGET.load(Relaxed));
    unsafe {
        let _ = PostMessageW(Some(target), msg, WPARAM(w), LPARAM(l));
    }
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _probe = crate::stats::probe("keyboard hook");
    HOOK_CALLS.fetch_add(1, Relaxed);
    if code >= 0 {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let injected_by_us = k.dwExtraInfo == crate::mouse::BECKON_INPUT_TAG;
        let vk = VIRTUAL_KEY(k.vkCode as u16);
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if down {
            crate::system::note_press(k.flags.0 & LLKHF_INJECTED.0 != 0);
        }
        if down && !injected_by_us && SWALLOWED.with(|c| c.get()) == vk.0 {
            let since = k
                .time
                .wrapping_sub(SWALLOWED_AT.with(|c| c.replace(k.time)));
            if since <= REPEAT_MS && !may_repeat(vk) {
                // Still held down: once is enough.
                return LRESULT(1);
            }
            // Pressed again: the release it waited for went to an admin window
            // or the lock screen. Don't take this press's release instead.
            SWALLOWED.with(|c| c.set(0));
        }
        let is_win = vk == VK_LWIN || vk == VK_RWIN;
        if !injected_by_us
            && down
            && !is_win
            && TYPE_DESKTOP.with(|c| c.get())
            && !WIN_DOWN.with(|c| c.get())
            && !key_held(VK_CONTROL)
            && !key_held(VK_MENU)
            && !key_held(VK_LWIN)
            && !key_held(VK_RWIN)
            && may_type(vk)
            && desktop_focused()
        {
            let shift = key_held(VK_SHIFT);
            if typed_char(vk, k.scanCode, shift, false).is_some() {
                let key = vk.0 as usize | (shift as usize) << 16;
                post(WM_BECKON_TYPED, key, k.scanCode as isize);
                return LRESULT(1);
            }
        }
        let o = OVERRIDES.with(|c| c.get());
        if !injected_by_us && o.volume {
            let which = match vk {
                VK_VOLUME_UP => Some(0),
                VK_VOLUME_DOWN => Some(1),
                VK_VOLUME_MUTE => Some(2),
                _ => None,
            };
            if let Some(w) = which {
                // Keep the key from Windows so its own pop-up never shows.
                if down {
                    post(WM_BECKON_VOLKEY, w, 0);
                }
                return LRESULT(1);
            }
        }
        if !injected_by_us && o.alt_tab {
            if let Some(r) = alt_tab_key(vk, down) {
                return r;
            }
        }
        if !injected_by_us && o.any() {
            let win_held = key_held(VK_LWIN) || key_held(VK_RWIN);
            if !is_win && WIN_DOWN.with(|c| c.get()) && !win_held {
                // Win was released where the hook couldn't see it (the lock
                // screen after Win+L, a UAC prompt, an admin window, sleep):
                // without this every key typed afterwards would count as a
                // Win+ shortcut until Win is pressed again.
                win_lost();
            }
            if is_win && down {
                // A press while Windows doesn't show the key as held is a new
                // press (a repeat shows it held): forget a stale earlier one.
                if !WIN_DOWN.with(|c| c.get()) || !win_held {
                    WIN_DOWN.with(|c| c.set(true));
                    OTHER.with(|c| c.set(false));
                    STEPPING.with(|c| c.set(false));
                }
            } else if is_win {
                let was_down = WIN_DOWN.with(|c| c.replace(false));
                let alone = was_down && !OTHER.with(|c| c.get());
                if STEPPING.with(|c| c.replace(false)) {
                    post(WM_BECKON_WINKEY, Shortcut::TaskCommit as usize, 0);
                }
                if alone && o.start {
                    send_mask();
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    post(
                        WM_BECKON_ACTION,
                        Action::StartFromKey.to_wparam(),
                        crate::app::pack_point(pt).0,
                    );
                }
            } else if down && WIN_DOWN.with(|c| c.get()) {
                OTHER.with(|c| c.set(true));
                // As the shell Beckon answers every Win+ key Explorer would.
                // Win+M / Win+Shift+M always: Explorer's undo (Win+Shift+M)
                // does nothing while its taskbar is hidden.
                let ctrl_alt = key_held(VK_CONTROL) && key_held(VK_MENU) && !key_held(VK_SHIFT);
                let shell_key =
                    ((o.shell || vk.0 == 0x4D) && !key_held(VK_CONTROL) && !key_held(VK_MENU))
                        .then(|| crate::shellkeys::key_for(vk, key_held(VK_SHIFT)))
                        .flatten()
                        .or_else(|| crate::shellkeys::stretch_key(vk).filter(|_| ctrl_alt));
                if let Some(k) = shell_key {
                    swallow(vk);
                    send_mask();
                    post(crate::shellkeys::WM_BECKON_SHELLKEY, k as usize, 0);
                    return LRESULT(1);
                }
                if let Some((s, n)) = shortcut_for(vk, &o) {
                    // Keep the key from Windows, and press the unassigned mask key
                    // so releasing Win doesn't open Windows Start.
                    swallow(vk);
                    send_mask();
                    if s == Shortcut::TaskStep {
                        STEPPING.with(|c| c.set(true));
                    }
                    post(WM_BECKON_WINKEY, s as usize, n);
                    return LRESULT(1);
                }
            } else if !down && SWALLOWED.with(|c| c.get()) == vk.0 {
                SWALLOWED.with(|c| c.set(0));
                return LRESULT(1);
            }
        }
        // Here the key goes on to the app in front: a bar may be in the way.
        if !injected_by_us
            && down
            && HIDE_TYPING.with(|c| c.get())
            && edits_text(vk)
            && ![VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
                .into_iter()
                .any(key_held)
        {
            post(WM_BECKON_TYPING, 0, 0);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// What the keyboard hook is for.
#[derive(Clone, Copy)]
pub struct KeyOptions {
    /// The Windows key shortcuts Beckon takes over.
    pub overrides: Overrides,
    /// Typing on the desktop starts a search.
    pub type_desktop: bool,
    /// Typing in an app hides the bar on its monitor.
    pub hide_typing: bool,
}

impl KeyOptions {
    pub fn any(&self) -> bool {
        self.overrides.any() || self.type_desktop || self.hide_typing
    }
}

impl WinKeyHook {
    /// Installs the hook on the calling thread, which must pump messages.
    pub fn install(o: KeyOptions) -> windows::core::Result<WinKeyHook> {
        OVERRIDES.with(|c| c.set(o.overrides));
        TYPE_DESKTOP.with(|c| c.set(o.type_desktop));
        HIDE_TYPING.with(|c| c.set(o.hide_typing));
        WIN_DOWN.with(|c| c.set(false));
        SWALLOWED.with(|c| c.set(0));
        STEPPING.with(|c| c.set(false));
        ALT_TABBING.store(false, Relaxed);
        TAB_SHIFT.with(|c| c.set(false));
        let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), None, 0)? };
        HOOK_LIVE.store(true, Relaxed);
        Ok(WinKeyHook(hook))
    }
}

impl Drop for WinKeyHook {
    fn drop(&mut self) {
        HOOK_LIVE.store(false, Relaxed);
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_keys_edit_text_and_others_do_not() {
        for vk in [VK_A, VK_Z, VK_0, VK_NUMPAD5, VK_OEM_COMMA, VK_DECIMAL] {
            assert!(edits_text(vk), "{vk:?}");
        }
        for vk in [VK_SPACE, VK_RETURN, VK_BACK, VK_PACKET] {
            assert!(edits_text(vk), "{vk:?}");
        }
        for vk in [
            VK_LEFT,
            VK_ESCAPE,
            VK_TAB,
            VK_F5,
            VK_LSHIFT,
            VK_LCONTROL,
            VK_LWIN,
            VK_VOLUME_UP,
            MASK_KEY,
        ] {
            assert!(!edits_text(vk), "{vk:?}");
        }
    }
}
