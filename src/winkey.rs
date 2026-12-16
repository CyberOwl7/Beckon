//! Optional: the Windows key opens Beckon's start menu instead of Windows Start,
//! and typing on an empty desktop opens it with what you typed.
//!
//! A low-level keyboard hook watches the Windows key. When it is pressed and
//! released on its own (no other key in between), a harmless unassigned key is
//! injected before the release so Windows does not open its Start menu, and
//! Beckon opens its own. Win+<key> shortcuts are untouched.
//!
//! When the desktop itself has focus (not a window, not an icon being
//! renamed), a letter or digit typed without Ctrl, Alt or Win is kept from the
//! desktop and sent to Beckon, which opens the start menu with it.

use std::cell::Cell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Action, WM_BECKON_ACTION};

thread_local! {
    static TARGET: Cell<isize> = const { Cell::new(0) };
    static WIN_DOWN: Cell<bool> = const { Cell::new(false) };
    static OTHER: Cell<bool> = const { Cell::new(false) };
    static WIN_KEY: Cell<bool> = const { Cell::new(false) };
    static TYPE_DESKTOP: Cell<bool> = const { Cell::new(false) };
}

/// Posted to the main window with the typed character in wParam.
pub const WM_BECKON_TYPED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 41;

fn key_held(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

/// True when the desktop (Progman/WorkerW) is in front and nothing on it is being edited.
fn desktop_focused() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let class = crate::winlist::class_of(fg);
        if class != "Progman" && class != "WorkerW" {
            return false;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gui).is_ok()
            && !gui.hwndFocus.is_invalid()
            && crate::winlist::class_of(gui.hwndFocus) == "Edit"
        {
            return false;
        }
        true
    }
}

/// The character for a plain letter or digit key, or None.
fn typed_char(vk: VIRTUAL_KEY) -> Option<char> {
    let shift = key_held(VK_SHIFT);
    match vk.0 {
        0x41..=0x5A => {
            let c = char::from(vk.0 as u8);
            let caps = unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0 };
            Some(if shift ^ caps {
                c
            } else {
                c.to_ascii_lowercase()
            })
        }
        0x30..=0x39 if !shift => Some(char::from(vk.0 as u8)),
        0x60..=0x69 => Some(char::from(b'0' + (vk.0 - 0x60) as u8)),
        _ => None,
    }
}

pub struct WinKeyHook(HHOOK);

/// VK 0xE8 is unassigned; pressing it cancels the Start menu like any other key.
const MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

fn send_mask() {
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

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let injected_by_us = k.dwExtraInfo == crate::mouse::BECKON_INPUT_TAG;
        let vk = VIRTUAL_KEY(k.vkCode as u16);
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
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
        {
            if let Some(c) = typed_char(vk) {
                if desktop_focused() {
                    let target = crate::util::isize_to_hwnd(TARGET.with(|c| c.get()));
                    let _ =
                        PostMessageW(Some(target), WM_BECKON_TYPED, WPARAM(c as usize), LPARAM(0));
                    return LRESULT(1);
                }
            }
        }
        if !injected_by_us && WIN_KEY.with(|c| c.get()) {
            if is_win && down {
                if !WIN_DOWN.with(|c| c.get()) {
                    WIN_DOWN.with(|c| c.set(true));
                    OTHER.with(|c| c.set(false));
                }
            } else if is_win {
                let alone = WIN_DOWN.with(|c| c.replace(false)) && !OTHER.with(|c| c.get());
                if alone {
                    send_mask();
                    let target = crate::util::isize_to_hwnd(TARGET.with(|c| c.get()));
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let packed = ((pt.y as u32 as u64) << 32) | (pt.x as u32 as u64);
                    let _ = PostMessageW(
                        Some(target),
                        WM_BECKON_ACTION,
                        WPARAM(Action::StartFromKey.to_wparam()),
                        LPARAM(packed as isize),
                    );
                }
            } else if down && WIN_DOWN.with(|c| c.get()) {
                OTHER.with(|c| c.set(true));
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

impl WinKeyHook {
    /// `win_key`: the Windows key opens Beckon's start menu. `type_desktop`:
    /// typing on the desktop starts a search.
    pub fn install(
        target: HWND,
        win_key: bool,
        type_desktop: bool,
    ) -> windows::core::Result<WinKeyHook> {
        TARGET.with(|c| c.set(target.0 as isize));
        WIN_KEY.with(|c| c.set(win_key));
        TYPE_DESKTOP.with(|c| c.set(type_desktop));
        WIN_DOWN.with(|c| c.set(false));
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), None, 0).map(WinKeyHook) }
    }
}

impl Drop for WinKeyHook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}
