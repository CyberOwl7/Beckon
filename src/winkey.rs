//! Optional: the Windows key opens Beckon's start menu instead of Windows Start.
//!
//! A low-level keyboard hook watches the Windows key. When it is pressed and
//! released on its own (no other key in between), a harmless unassigned key is
//! injected before the release so Windows does not open its Start menu, and
//! Beckon opens its own. Win+<key> shortcuts are untouched.

use std::cell::Cell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::app::{Action, WM_BECKON_ACTION};

thread_local! {
    static TARGET: Cell<isize> = const { Cell::new(0) };
    static WIN_DOWN: Cell<bool> = const { Cell::new(false) };
    static OTHER: Cell<bool> = const { Cell::new(false) };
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
        if !injected_by_us {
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
    pub fn install(target: HWND) -> windows::core::Result<WinKeyHook> {
        TARGET.with(|c| c.set(target.0 as isize));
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
