//! Low-level mouse hook for the mouse triggers:
//! - double right-click (or double wheel click, per settings): opens the menu
//!   at the cursor. The first click still reaches the app; only the second is
//!   Beckon's, so single clicks are never delayed.
//! - one right-click on empty desktop: opens the menu (Shift+right-click on
//!   Explorer's desktop stays Explorer's)
//! - hold left while dragging a window, then click right: toggles zones
//!
//! The hook only reads button state and posts a message; nothing slow runs
//! here. It runs on a thread of its own (see `hooks`).

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::Action;
use crate::config::MenuClick;
use crate::winkey::key_held;

/// dwExtraInfo on any mouse input Beckon synthesizes, so the hook skips it.
pub const BECKON_INPUT_TAG: usize = 0xBEC0_0001;

/// The main window.
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// A `MenuClick`.
static MENU_CLICK: AtomicU8 = AtomicU8::new(MenuClick::Right as u8);
static DESKTOP_RIGHT: AtomicBool = AtomicBool::new(true);
static ZONES_ENABLED: AtomicBool = AtomicBool::new(true);
/// The last press of the menu's button that could start a double-click.
static LAST_DOWN_TIME: AtomicU32 = AtomicU32::new(0);
/// Window currently being moved or resized by the user (0 if none).
static MOVING: AtomicIsize = AtomicIsize::new(0);
/// The window is being resized, not moved.
static RESIZING: AtomicBool = AtomicBool::new(false);
/// The last drag ended with the button still down (Esc).
static DRAG_CANCELLED: AtomicBool = AtomicBool::new(false);
static HOOK_CALLS: AtomicU32 = AtomicU32::new(0);
static HOOK_LIVE: AtomicBool = AtomicBool::new(false);

// What only the hooks use.
thread_local! {
    static LAST_DOWN_PT: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    static SWALLOW_MUP: Cell<bool> = const { Cell::new(false) };
    static SWALLOW_RUP: Cell<bool> = const { Cell::new(false) };
    static LEFT_DOWN: Cell<bool> = const { Cell::new(false) };
    /// Where the left button last went down, and was let go since.
    static LEFT_AT: Cell<(POINT, Option<POINT>)> =
        const { Cell::new((POINT { x: 0, y: 0 }, None)) };
}

/// A right-press on Explorer's desktop, held back while Explorer is asked
/// whether an icon is under it (the answer comes from another thread).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    None,
    /// The press is held back and the button is still down.
    Down,
    /// Press and release both held back: a plain click.
    Clicked,
    /// On an icon, while still down: Beckon's copy of the press is on its way.
    Handed,
    /// Beckon's copy reached Explorer: the real release goes there too.
    Passed,
    /// The real release came before Beckon's copy: Explorer is owed one.
    UpOwed,
}

/// The held press and where it was: an answer about an older press is ignored.
/// Never locked while sending input: that waits for the hook, which needs it.
static HELD: Mutex<(Held, (i32, i32))> = Mutex::new((Held::None, (0, 0)));

fn held() -> MutexGuard<'static, (Held, (i32, i32))> {
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Explorer has an icon under the right-press held back at `at`: give it the
/// press there. Still held, only the press goes, so the real release (or a
/// right-drag to Copy/Move) reaches Explorer too; already released, a whole
/// click.
pub fn hand_press_to_explorer(at: POINT) {
    let was = {
        let mut h = held();
        if h.1 != (at.x, at.y) {
            return;
        }
        let was = h.0;
        h.0 = match was {
            Held::Down => Held::Handed,
            Held::Clicked => Held::None,
            other => other,
        };
        was
    };
    let (down, up) = right_button();
    match was {
        Held::Down => inject_at(at, &[down]),
        Held::Clicked => inject_at(at, &[down, up]),
        _ => {}
    }
}

/// The hook saw Beckon's own right-press go by.
fn own_right_down() {
    let owed = {
        let mut h = held();
        let was = h.0;
        match was {
            Held::Handed => h.0 = Held::Passed,
            Held::UpOwed => h.0 = Held::None,
            _ => {}
        }
        was == Held::UpOwed
    };
    if owed {
        send(&[button(right_button().1)]);
    }
}

/// A right release: whether to swallow it, or None if it isn't a held one.
fn held_right_up() -> Option<bool> {
    let mut h = held();
    let (next, eat) = match h.0 {
        Held::Down => (Held::Clicked, true),
        Held::Handed => (Held::UpOwed, true),
        Held::Passed => (Held::None, false),
        _ => return None,
    };
    h.0 = next;
    Some(eat)
}

/// A new right-press while an earlier held one still waits for its release:
/// that release never reached the hook. If Beckon's copy of that press is on
/// its way to Explorer, Explorer is owed the release.
fn after_lost_release(held: Held) -> Held {
    match held {
        Held::Down | Held::Passed => Held::None,
        Held::Handed => Held::UpOwed,
        other => other,
    }
}

/// The right button's press and release for SendInput, which means the
/// physical buttons: with the buttons swapped, the left one is the right one.
fn right_button() -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
    } else {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
    }
}

fn button(flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                dwExtraInfo: BECKON_INPUT_TAG,
                ..Default::default()
            },
        },
    }
}

/// Tagged input, so the hook skips it.
fn send(inputs: &[INPUT]) {
    unsafe {
        SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// `buttons` at `at`, then the pointer back where it is now, in one batch so
/// nothing the user does lands in between.
fn inject_at(at: POINT, buttons: &[MOUSE_EVENT_FLAGS]) {
    let mut now = at;
    let (vx, vy, vw, vh) = unsafe {
        let _ = GetCursorPos(&mut now);
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let move_to = |p: POINT| {
        let norm = |v: i32, origin: i32, size: i32| {
            ((v - origin) as i64 * 65535 / (size - 1).max(1) as i64) as i32
        };
        let mut i = button(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
        i.Anonymous.mi.dx = norm(p.x, vx, vw);
        i.Anonymous.mi.dy = norm(p.y, vy, vh);
        i
    };
    let mut inputs = vec![move_to(at)];
    inputs.extend(buttons.iter().map(|&f| button(f)));
    inputs.push(move_to(now));
    send(&inputs);
}

pub struct MouseHooks {
    ll: HHOOK,
    movesize: HWINEVENTHOOK,
}

pub fn set_options(menu: MenuClick, desktop_right: bool, zones: bool) {
    MENU_CLICK.store(menu as u8, Relaxed);
    DESKTOP_RIGHT.store(desktop_right, Relaxed);
    ZONES_ENABLED.store(zones, Relaxed);
    LAST_DOWN_TIME.store(0, Relaxed);
}

/// The window that gets what the hooks see.
pub fn set_target(main: HWND) {
    TARGET.store(main.0 as isize, Relaxed);
}

fn target() -> HWND {
    crate::util::isize_to_hwnd(TARGET.load(Relaxed))
}

fn opens_menu(click: MenuClick) -> bool {
    MENU_CLICK.load(Relaxed) == click as u8
}

/// True when this press is the second of a double-click with the last one.
/// Otherwise remembers it as a possible first click.
fn second_click(info: &MSLLHOOKSTRUCT) -> bool {
    let last_t = LAST_DOWN_TIME.load(Relaxed);
    let (lx, ly) = LAST_DOWN_PT.with(|c| c.get());
    let (dt, dx, dy) = unsafe {
        (
            windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime(),
            GetSystemMetrics(SM_CXDOUBLECLK) / 2,
            GetSystemMetrics(SM_CYDOUBLECLK) / 2,
        )
    };
    let close = (info.pt.x - lx).abs() <= dx && (info.pt.y - ly).abs() <= dy;
    if last_t != 0 && info.time.wrapping_sub(last_t) <= dt && close {
        LAST_DOWN_TIME.store(0, Relaxed);
        return true;
    }
    LAST_DOWN_TIME.store(info.time.max(1), Relaxed);
    LAST_DOWN_PT.with(|c| c.set((info.pt.x, info.pt.y)));
    false
}

fn shift_down() -> bool {
    key_held(windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT)
}

/// The desktop under `pt`: Some(true) for Beckon's own (shell mode),
/// Some(false) for Explorer's or the desktop process's, None when something else is there.
fn desktop_at(pt: POINT) -> Option<bool> {
    unsafe {
        let w = WindowFromPoint(pt);
        if w.is_invalid() {
            return None;
        }
        let root = GetAncestor(w, GA_ROOT);
        let class = crate::util::class_name(root);
        if !crate::gamemode::desktop_class(&class) {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(root, Some(&mut pid));
        Some(pid == std::process::id())
    }
}

/// Window the user is dragging right now, if any.
pub fn moving_window() -> Option<HWND> {
    let v = MOVING.load(Relaxed);
    (v != 0).then(|| crate::util::isize_to_hwnd(v))
}

/// The drag going on turned out to resize the window.
pub fn set_resizing(on: bool) {
    RESIZING.store(on, Relaxed);
}

/// Whether the last window drag was cancelled with Esc.
pub fn drag_cancelled() -> bool {
    DRAG_CANCELLED.load(Relaxed)
}

fn post(action: Action, pt: POINT) {
    crate::app::post_action(target(), action, pt);
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Moves arrive hundreds of times a second: count every call, but time only
    // one in 64 (timing itself costs two system calls).
    let n = HOOK_CALLS.fetch_add(1, Relaxed).wrapping_add(1);
    // Counted 64 at a time: the counters sit behind a lock, and this runs
    // for every mouse move on the PC.
    let batch = n.is_multiple_of(64);
    if batch {
        crate::stats::count_many("mouse hook", 64);
    }
    let _probe = batch.then(|| crate::stats::probe("mouse hook, 1 in 64 timed"));
    if code == HC_ACTION as i32 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        // Input from remapping tools (and test automation) counts; only input
        // Beckon itself injects, tagged with BECKON_INPUT_TAG, is ignored.
        let injected = info.flags & LLMHF_INJECTED != 0;
        let ours = injected && info.dwExtraInfo == BECKON_INPUT_TAG;
        if matches!(
            wparam.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN
        ) {
            crate::system::note_press(injected);
        }
        if !ours
            && matches!(
                wparam.0 as u32,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            )
        {
            crate::menu::pointer_pressed(info.pt);
        }
        if wparam.0 as u32 == WM_MOUSEMOVE {
            crate::bar::pointer_moved(info.pt);
        }
        if ours && wparam.0 as u32 == WM_RBUTTONDOWN {
            own_right_down();
        }
        if !ours {
            if let Some(eat) = handle(wparam.0 as u32, info) {
                if eat {
                    return LRESULT(1);
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Whether the button that drags windows is held. The hook's own record can
/// be stale: its release is hidden while an admin window has the focus, so
/// Windows is asked as well. Either physical button counts, since the two may
/// be swapped and the one just pressed is not reported as held yet.
fn left_really_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LBUTTON, VK_RBUTTON};
    if !LEFT_DOWN.with(|c| c.get()) {
        return false;
    }
    let down = key_held(VK_LBUTTON) || key_held(VK_RBUTTON);
    if !down {
        LEFT_DOWN.with(|c| c.set(false));
    }
    down
}

/// How many times the mouse hook has run (for the hook watchdog).
pub fn hook_calls() -> u32 {
    HOOK_CALLS.load(Relaxed)
}

/// Returns Some(true) when the event must be swallowed.
fn handle(msg: u32, info: &MSLLHOOKSTRUCT) -> Option<bool> {
    match msg {
        WM_LBUTTONDOWN => {
            LEFT_DOWN.with(|c| c.set(true));
            LEFT_AT.with(|c| c.set((info.pt, None)));
        }
        WM_LBUTTONUP => {
            LEFT_DOWN.with(|c| c.set(false));
            LEFT_AT.with(|c| c.set((c.get().0, Some(info.pt))));
        }
        _ => {}
    }
    // A release that never reached the hook (it went to an admin window or the
    // lock screen) must not leave a later, unrelated release swallowed.
    match msg {
        WM_MBUTTONDOWN => SWALLOW_MUP.with(|c| c.set(false)),
        WM_RBUTTONDOWN => {
            SWALLOW_RUP.with(|c| c.set(false));
            let mut h = held();
            h.0 = after_lost_release(h.0);
        }
        _ => {}
    }
    match msg {
        WM_MBUTTONDOWN
            if opens_menu(MenuClick::Wheel) && !crate::gamemode::blocks_menu_click(info.pt) =>
        {
            if second_click(info) {
                // Second click of a double-click: swallow it and its release.
                SWALLOW_MUP.with(|c| c.set(true));
                post(Action::Menu(crate::app::MenuSection::Full), info.pt);
                return Some(true);
            }
        }
        WM_MBUTTONUP if SWALLOW_MUP.with(|c| c.replace(false)) => return Some(true),
        WM_RBUTTONDOWN => {
            if ZONES_ENABLED.load(Relaxed)
                && left_really_down()
                && MOVING.load(Relaxed) != 0
                && !RESIZING.load(Relaxed)
            {
                SWALLOW_RUP.with(|c| c.set(true));
                post(Action::ZonesToggle, info.pt);
                return Some(true);
            }
            if DESKTOP_RIGHT.load(Relaxed) {
                // Shift+right-click on Explorer's desktop is left to Explorer,
                // so its own desktop menu stays in reach.
                let desktop = desktop_at(info.pt).filter(|ours| *ours || !shift_down());
                if let Some(ours) = desktop {
                    // One right-click on the desktop is enough. Explorer's
                    // desktop is checked for an icon under the pointer first;
                    // a press on an icon is handed back to Explorer.
                    LAST_DOWN_TIME.store(0, Relaxed);
                    if ours {
                        SWALLOW_RUP.with(|c| c.set(true));
                        post(Action::Menu(crate::app::MenuSection::Full), info.pt);
                    } else {
                        *held() = (Held::Down, (info.pt.x, info.pt.y));
                        post(Action::DesktopRightClick, info.pt);
                    }
                    return Some(true);
                }
            }
            if opens_menu(MenuClick::Right)
                && !crate::gamemode::blocks_menu_click(info.pt)
                && second_click(info)
            {
                // The first click already went to the app (and may have opened
                // its context menu): swallow the second and its release.
                SWALLOW_RUP.with(|c| c.set(true));
                post(Action::MenuFromRightClick, info.pt);
                return Some(true);
            }
        }
        WM_RBUTTONUP => {
            if let Some(eat) = held_right_up() {
                return Some(eat);
            }
            if SWALLOW_RUP.with(|c| c.replace(false)) {
                return Some(true);
            }
        }
        _ => {}
    }
    None
}

unsafe extern "system" fn movesize_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 {
        return;
    }
    match event {
        EVENT_SYSTEM_MOVESIZESTART => {
            RESIZING.store(false, Relaxed);
            MOVING.store(hwnd.0 as isize, Relaxed);
            let at = if left_really_down() {
                LEFT_AT.with(|c| c.get().0)
            } else {
                crate::util::pointer()
            };
            post(Action::DragStarted, at);
        }
        EVENT_SYSTEM_MOVESIZEEND => {
            MOVING.store(0, Relaxed);
            // Letting go ends a drag; still holding, it was Esc.
            DRAG_CANCELLED.store(left_really_down(), Relaxed);
            // Where the button was let go: the pointer may have moved on.
            let at = LEFT_AT
                .with(|c| c.get().1)
                .unwrap_or_else(crate::util::pointer);
            post(Action::DragEnded, at);
        }
        _ => {}
    }
}

impl MouseHooks {
    /// Installs both hooks on the calling thread, which must pump messages.
    pub fn install() -> windows::core::Result<MouseHooks> {
        unsafe {
            let ll = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_proc), None, 0)?;
            let movesize = SetWinEventHook(
                EVENT_SYSTEM_MOVESIZESTART,
                EVENT_SYSTEM_MOVESIZEEND,
                None,
                Some(movesize_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            HOOK_LIVE.store(true, Relaxed);
            Ok(MouseHooks { ll, movesize })
        }
    }
}

/// True while the low-level mouse hook is installed.
pub fn hook_live() -> bool {
    HOOK_LIVE.load(Relaxed)
}

impl Drop for MouseHooks {
    fn drop(&mut self) {
        HOOK_LIVE.store(false, Relaxed);
        unsafe {
            let _ = UnhookWindowsHookEx(self.ll);
            if !self.movesize.is_invalid() {
                let _ = UnhookWinEvent(self.movesize);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_release_does_not_touch_the_next_click() {
        // As the hook runs it: a new press, then its release.
        let next_release = |held| {
            super::held().0 = after_lost_release(held);
            held_right_up()
        };
        for held in [Held::None, Held::Down, Held::Handed, Held::Passed] {
            assert_eq!(next_release(held), None);
        }
        // Explorer still gets the release it is owed.
        assert!(after_lost_release(Held::Handed) == Held::UpOwed);
    }
}
