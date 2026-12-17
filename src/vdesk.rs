//! Virtual desktops: list, switch, create, and move windows between them.
//!
//! The list and names come from Explorer's registry keys, which are stable
//! across Windows 11 builds. Switching uses the same keys as Ctrl+Win+Left/Right.
//! Moving another app's window needs Explorer's internal COM interfaces,
//! whose layout changes between Windows builds; Beckon uses them only on the
//! builds it knows (24H2 and later) and says so when it can't.

use std::ffi::c_void;

use windows::core::{interface, IUnknown, Interface, GUID, HRESULT};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};

#[derive(Debug, Clone, PartialEq)]
pub struct Desktop {
    pub id: GUID,
    pub name: String,
}

const KEY: windows::core::PCWSTR =
    windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops");

fn read_binary(sub: &str, value: &str) -> Option<Vec<u8>> {
    let key = windows::core::HSTRING::from(sub);
    let val = windows::core::HSTRING::from(value);
    unsafe {
        let mut size = 0u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &val,
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        )
        .is_err()
        {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &val,
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        buf.truncate(size as usize);
        Some(buf)
    }
}

fn read_string(sub: &str, value: &str) -> Option<String> {
    let key = windows::core::HSTRING::from(sub);
    let val = windows::core::HSTRING::from(value);
    unsafe {
        let mut buf = [0u16; 260];
        let mut size = (buf.len() * 2) as u32;
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &val,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        let n = (size as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

fn guid_from(b: &[u8]) -> GUID {
    GUID::from_values(
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    )
}

fn key_path() -> String {
    String::from_utf16_lossy(unsafe { KEY.as_wide() })
}

/// All desktops in order, and the index of the current one.
pub fn list() -> (Vec<Desktop>, usize) {
    let base = key_path();
    let ids = read_binary(&base, "VirtualDesktopIDs").unwrap_or_default();
    let desktops: Vec<Desktop> = ids
        .chunks_exact(16)
        .enumerate()
        .map(|(i, c)| {
            let id = guid_from(c);
            let name = read_string(&format!("{base}\\Desktops\\{{{id:?}}}"), "Name")
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("Desktop {}", i + 1));
            Desktop { id, name }
        })
        .collect();
    let current = read_binary(&base, "CurrentVirtualDesktop")
        .filter(|b| b.len() >= 16)
        .map(|b| guid_from(&b))
        .and_then(|g| desktops.iter().position(|d| d.id == g))
        .unwrap_or(0);
    (desktops, current)
}

fn send_keys(keys: &[(VIRTUAL_KEY, bool)]) {
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|(vk, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: *vk,
                    wScan: 0,
                    dwFlags: if *up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    } | if matches!(*vk, VK_LEFT | VK_RIGHT | VK_LWIN) {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: crate::mouse::BECKON_INPUT_TAG,
                },
            },
        })
        .collect();
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Ctrl+Win+<key>.
fn ctrl_win(key: VIRTUAL_KEY) {
    send_keys(&[
        (VK_LCONTROL, false),
        (VK_LWIN, false),
        (key, false),
        (key, true),
        (VK_LWIN, true),
        (VK_LCONTROL, true),
    ]);
}

/// Switches to desktop `index`.
pub fn switch_to(index: usize) {
    if internal::switch(index).is_ok() {
        return;
    }
    let (all, cur) = list();
    if index >= all.len() || index == cur {
        return;
    }
    let (key, steps) = if index > cur {
        (VK_RIGHT, index - cur)
    } else {
        (VK_LEFT, cur - index)
    };
    for _ in 0..steps {
        ctrl_win(key);
    }
}

/// Switches one desktop left (-1) or right (+1), if there is one.
pub fn step(delta: i32) {
    let (all, cur) = list();
    let next = cur as i32 + delta;
    if next >= 0 && (next as usize) < all.len() {
        switch_to(next as usize);
    }
}

/// Adds a desktop and switches to it.
pub fn create() {
    ctrl_win(VK_D);
}

/// Moves `hwnd` to desktop `index`. Err with a reason the user can read.
pub fn move_window(hwnd: HWND, index: usize) -> Result<(), String> {
    let (all, _) = list();
    let Some(target) = all.get(index) else {
        return Err("That desktop no longer exists".into());
    };
    // The public API can move our own windows.
    let mut pid = 0u32;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == std::process::id() {
        let r = unsafe {
            let m: IVirtualDesktopManager =
                CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)
                    .map_err(|e| e.to_string())?;
            m.MoveWindowToDesktop(hwnd, &target.id)
        };
        return r.map_err(|e| e.to_string());
    }
    internal::move_view(hwnd, index).map_err(|e| {
        tracing::warn!("moving a window to another desktop failed: {e}");
        if internal::supported() {
            format!("Windows refused to move the window ({e})")
        } else {
            "Moving windows between desktops isn't supported on this Windows build yet".into()
        }
    })
}

/// Whether `hwnd` is on another desktop than the current one.
pub fn on_other_desktop(hwnd: HWND) -> bool {
    thread_local! {
        static MGR: Option<IVirtualDesktopManager> =
            unsafe { CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).ok() };
    }
    MGR.with(|m| {
        m.as_ref()
            .and_then(|m| unsafe { m.IsWindowOnCurrentVirtualDesktop(hwnd).ok() })
            .is_some_and(|on| !on.as_bool())
    })
}

/// Whether `hwnd` shows on all desktops; None when Windows won't say
/// (unsupported build), so the menu can leave the option out.
pub fn on_all_desktops(hwnd: HWND) -> Option<bool> {
    internal::is_view_pinned(hwnd).ok()
}

/// Shows `hwnd` on every desktop (true) or only the current one.
pub fn set_on_all_desktops(hwnd: HWND, on: bool) {
    if let Err(e) = internal::pin_view(hwnd, on) {
        tracing::warn!("show on all desktops failed: {e}");
    }
}

// ---------- Explorer's internal interfaces (Windows 11 24H2, build 26100+) ----------

#[allow(non_snake_case)]
mod internal {
    use super::*;

    const CLSID_IMMERSIVE_SHELL: GUID = GUID::from_u128(0xC2F03A33_21F5_47FA_B4BB_156362A2F239);
    const SID_VDM_INTERNAL: GUID = GUID::from_u128(0xC5E0CDCA_7B6E_41B2_9FC4_D93975CC467B);

    #[interface("53F5CA0B-158F-4124-900C-057158060B27")]
    unsafe trait IVirtualDesktopManagerInternal: IUnknown {
        fn GetCount(&self, count: *mut u32) -> HRESULT;
        fn MoveViewToDesktop(&self, view: *mut c_void, desktop: *mut c_void) -> HRESULT;
        fn CanViewMoveDesktops(&self, view: *mut c_void, can: *mut i32) -> HRESULT;
        fn GetCurrentDesktop(&self, desktop: *mut *mut c_void) -> HRESULT;
        fn GetDesktops(&self, desktops: *mut *mut c_void) -> HRESULT;
        fn GetAdjacentDesktop(&self, from: *mut c_void, dir: u32, out: *mut *mut c_void)
            -> HRESULT;
        fn SwitchDesktop(&self, desktop: *mut c_void) -> HRESULT;
    }

    #[interface("1841C6D7-4F9D-42C0-AF41-8747538F10E5")]
    unsafe trait IApplicationViewCollection: IUnknown {
        fn GetViews(&self, out: *mut *mut c_void) -> HRESULT;
        fn GetViewsByZOrder(&self, out: *mut *mut c_void) -> HRESULT;
        fn GetViewsByAppUserModelId(&self, id: *const u16, out: *mut *mut c_void) -> HRESULT;
        fn GetViewForHwnd(&self, hwnd: HWND, out: *mut *mut c_void) -> HRESULT;
    }

    #[interface("4CE81583-1E4C-4632-A621-07A53543148F")]
    unsafe trait IVirtualDesktopPinnedApps: IUnknown {
        fn IsAppIdPinned(&self, id: *const u16, out: *mut i32) -> HRESULT;
        fn PinAppID(&self, id: *const u16) -> HRESULT;
        fn UnpinAppID(&self, id: *const u16) -> HRESULT;
        fn IsViewPinned(&self, view: *mut c_void, out: *mut i32) -> HRESULT;
        fn PinView(&self, view: *mut c_void) -> HRESULT;
        fn UnpinView(&self, view: *mut c_void) -> HRESULT;
    }

    const SID_PINNED_APPS: GUID = GUID::from_u128(0xB5A399E7_1C87_46B8_88E9_FC5747B171BD);

    fn pinned_view(hwnd: HWND) -> windows::core::Result<(IVirtualDesktopPinnedApps, IUnknown)> {
        let sp = shell()?;
        let pins: IVirtualDesktopPinnedApps = unsafe { sp.QueryService(&SID_PINNED_APPS)? };
        let views: IApplicationViewCollection =
            unsafe { sp.QueryService(&IApplicationViewCollection::IID)? };
        unsafe {
            let mut view: *mut c_void = std::ptr::null_mut();
            views.GetViewForHwnd(hwnd, &mut view).ok()?;
            Ok((pins, IUnknown::from_raw(view)))
        }
    }

    /// Whether the window shows on every desktop.
    pub fn is_view_pinned(hwnd: HWND) -> windows::core::Result<bool> {
        let (pins, view) = pinned_view(hwnd)?;
        let mut on = 0i32;
        unsafe { pins.IsViewPinned(view.as_raw(), &mut on).ok()? };
        Ok(on != 0)
    }

    pub fn pin_view(hwnd: HWND, on: bool) -> windows::core::Result<()> {
        let (pins, view) = pinned_view(hwnd)?;
        unsafe {
            if on {
                pins.PinView(view.as_raw()).ok()
            } else {
                pins.UnpinView(view.as_raw()).ok()
            }
        }
    }

    const IID_IVIRTUAL_DESKTOP: GUID = GUID::from_u128(0x3F07F4BE_B107_441A_AF0F_39D82529072C);

    pub fn supported() -> bool {
        build() >= 26100
    }

    fn build() -> u32 {
        let key = windows::core::HSTRING::from("Software\\Microsoft\\Windows NT\\CurrentVersion");
        let val = windows::core::HSTRING::from("CurrentBuildNumber");
        let mut buf = [0u16; 32];
        let mut size = (buf.len() * 2) as u32;
        let ok = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &key,
                &val,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut size),
            )
            .is_ok()
        };
        if !ok {
            return 0;
        }
        let n = (size as usize / 2).saturating_sub(1);
        String::from_utf16_lossy(&buf[..n])
            .trim()
            .parse()
            .unwrap_or(0)
    }

    fn shell() -> windows::core::Result<IServiceProvider> {
        if !supported() {
            return Err(windows::core::Error::from_hresult(HRESULT(
                0x80004001u32 as i32,
            )));
        }
        unsafe { CoCreateInstance(&CLSID_IMMERSIVE_SHELL, None, CLSCTX_LOCAL_SERVER) }
    }

    fn manager(sp: &IServiceProvider) -> windows::core::Result<IVirtualDesktopManagerInternal> {
        unsafe { sp.QueryService(&SID_VDM_INTERNAL) }
    }

    /// The desktop object at `index`, as a raw (owned) pointer wrapped in IUnknown.
    fn desktop_at(
        m: &IVirtualDesktopManagerInternal,
        index: usize,
    ) -> windows::core::Result<IUnknown> {
        unsafe {
            let mut arr: *mut c_void = std::ptr::null_mut();
            m.GetDesktops(&mut arr).ok()?;
            let arr = windows::Win32::UI::Shell::Common::IObjectArray::from_raw(arr);
            let mut out: *mut c_void = std::ptr::null_mut();
            (Interface::vtable(&arr).GetAt)(
                Interface::as_raw(&arr),
                index as u32,
                &IID_IVIRTUAL_DESKTOP,
                &mut out,
            )
            .ok()?;
            Ok(IUnknown::from_raw(out))
        }
    }

    pub fn switch(index: usize) -> windows::core::Result<()> {
        let sp = shell()?;
        let m = manager(&sp)?;
        let d = desktop_at(&m, index)?;
        unsafe { m.SwitchDesktop(d.as_raw()).ok() }
    }

    pub fn move_view(hwnd: HWND, index: usize) -> windows::core::Result<()> {
        let sp = shell()?;
        let m = manager(&sp)?;
        let views: IApplicationViewCollection =
            unsafe { sp.QueryService(&IApplicationViewCollection::IID)? };
        let d = desktop_at(&m, index)?;
        unsafe {
            let mut view: *mut c_void = std::ptr::null_mut();
            views.GetViewForHwnd(hwnd, &mut view).ok()?;
            let view = IUnknown::from_raw(view);
            m.MoveViewToDesktop(view.as_raw(), d.as_raw()).ok()
        }
    }
}
