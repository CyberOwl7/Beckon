//! Thumbnail toolbar buttons (ITaskbarList3::ThumbBarAddButtons and friends):
//! the small buttons apps put under their taskbar preview, like play/pause in
//! a music player. Windows sends them to the taskbar as undocumented messages;
//! the layout below was read off a test app on a real PC (test run 5):
//!
//! - WM_USER+76 add / +77 update: wParam = window, lParam = shared memory
//!   (SHLockShared with the app's process id) holding a u32 count, then that
//!   many 540-byte buttons: mask, id, bitmap index, a 32-bit icon handle,
//!   tooltip (260 UTF-16 units), flags.
//! - WM_USER+78 image list: a u32 size, then the list as ImageList_Write saved it.
//!
//! A click goes back to the app as WM_COMMAND with HIWORD THBN_CLICKED.

use std::collections::HashMap;
use std::sync::Mutex;

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::UI::Controls::{
    ImageList_Destroy, ImageList_GetIcon, ImageList_GetImageCount, ImageList_Read, ILD_NORMAL,
};
use windows::Win32::UI::Shell::{SHCreateMemStream, SHLockShared, SHUnlockShared};
use windows::Win32::UI::WindowsAndMessaging::*;

const MSG_ADD: u32 = WM_USER + 76;
const MSG_IMAGES: u32 = WM_USER + 78;
const BUTTON_SIZE: usize = 540;
const MAX_BUTTONS: usize = 7;

const THB_BITMAP: u32 = 1;
const THB_ICON: u32 = 2;
const THB_TOOLTIP: u32 = 4;
const THB_FLAGS: u32 = 8;
pub const THBF_DISABLED: u32 = 1;
pub const THBF_DISMISSONCLICK: u32 = 2;
pub const THBF_NOBACKGROUND: u32 = 4;
pub const THBF_HIDDEN: u32 = 8;
pub const THBF_NONINTERACTIVE: u32 = 0x10;
const THBN_CLICKED: usize = 0x1800;

#[derive(Clone, Debug, Default)]
struct Btn {
    id: u32,
    bitmap: Option<u32>,
    /// Our own copy of the app's icon (0 = none).
    icon: isize,
    tip: String,
    flags: u32,
}

#[derive(Default)]
struct Bar {
    buttons: Vec<Btn>,
    /// Icons cut from the app's image list (our copies).
    images: Vec<isize>,
    /// Changes whenever anything does, for the icon cache.
    version: u64,
}

static BARS: Mutex<Option<HashMap<isize, Bar>>> = Mutex::new(None);
static VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A button as the preview draws it.
#[derive(Clone, Debug)]
pub struct Button {
    pub id: u32,
    pub icon: isize,
    /// Cache key for the icon bitmap.
    pub key: u64,
    pub tip: String,
    pub flags: u32,
}

fn with<R>(f: impl FnOnce(&mut HashMap<isize, Bar>) -> R) -> Option<R> {
    let mut g = BARS.lock().ok()?;
    Some(f(g.get_or_insert_with(HashMap::new)))
}

/// Handles one of the thumbnail toolbar messages; false if it isn't one.
pub fn handle(msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    if !(MSG_ADD..=MSG_IMAGES).contains(&msg) {
        return false;
    }
    let hwnd = wparam.0 as isize;
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid));
    }
    if pid == 0 || lparam.0 == 0 {
        return true;
    }
    unsafe {
        let p = SHLockShared(HANDLE(lparam.0 as *mut _), pid);
        if p.is_null() {
            return true;
        }
        let mut mbi = windows::Win32::System::Memory::MEMORY_BASIC_INFORMATION::default();
        let size = if windows::Win32::System::Memory::VirtualQuery(
            Some(p),
            &mut mbi,
            std::mem::size_of_val(&mbi),
        ) != 0
        {
            mbi.RegionSize - (p as usize - mbi.BaseAddress as usize)
        } else {
            0
        };
        let data = std::slice::from_raw_parts(p as *const u8, size);
        match msg {
            MSG_IMAGES => set_images(hwnd, data),
            _ => set_buttons(hwnd, data, msg == MSG_ADD),
        }
        let _ = SHUnlockShared(p);
    }
    crate::preview::repaint();
    true
}

fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn set_buttons(hwnd: isize, data: &[u8], add: bool) {
    let Some(count) = u32_at(data, 0) else { return };
    let count = (count as usize).min(MAX_BUTTONS);
    let mut parsed = Vec::new();
    for i in 0..count {
        let at = 4 + i * BUTTON_SIZE;
        let Some(b) = data.get(at..at + BUTTON_SIZE) else {
            break;
        };
        let mask = u32_at(b, 0).unwrap_or(0);
        let id = u32_at(b, 4).unwrap_or(0);
        let bitmap = u32_at(b, 8).unwrap_or(0);
        let icon = u32_at(b, 12).unwrap_or(0) as i32 as isize;
        let tip: Vec<u16> = b[16..16 + 520]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();
        let flags = u32_at(b, 536).unwrap_or(0);
        parsed.push((
            mask,
            id,
            bitmap,
            icon,
            String::from_utf16_lossy(&tip),
            flags,
        ));
    }
    let version = VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    with(|bars| {
        let bar = bars.entry(hwnd).or_default();
        if add {
            for b in bar.buttons.drain(..) {
                destroy(b.icon);
            }
        }
        for (mask, id, bitmap, icon, tip, flags) in parsed {
            let idx = match bar.buttons.iter().position(|b| b.id == id) {
                Some(i) => i,
                None if add => {
                    bar.buttons.push(Btn {
                        id,
                        ..Default::default()
                    });
                    bar.buttons.len() - 1
                }
                None => continue,
            };
            let btn = &mut bar.buttons[idx];
            if mask & THB_BITMAP != 0 {
                btn.bitmap = Some(bitmap);
            }
            if mask & THB_ICON != 0 {
                destroy(btn.icon);
                btn.icon = copy(icon);
            }
            if mask & THB_TOOLTIP != 0 {
                btn.tip = tip;
            }
            if mask & THB_FLAGS != 0 {
                btn.flags = flags;
            }
        }
        bar.version = version;
    });
}

fn set_images(hwnd: isize, data: &[u8]) {
    let Some(size) = u32_at(data, 0) else { return };
    let Some(blob) = data.get(4..4 + size as usize) else {
        return;
    };
    let mut icons = Vec::new();
    unsafe {
        let Some(stream) = SHCreateMemStream(Some(blob)) else {
            return;
        };
        let list = ImageList_Read(&stream);
        if list.is_invalid() {
            tracing::warn!("thumbnail buttons: image list unreadable");
            return;
        }
        for i in 0..ImageList_GetImageCount(list).min(32) {
            icons.push(ImageList_GetIcon(list, i, ILD_NORMAL).0 as isize);
        }
        let _ = ImageList_Destroy(Some(list));
    }
    let version = VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    with(|bars| {
        let bar = bars.entry(hwnd).or_default();
        for i in bar.images.drain(..) {
            destroy(i);
        }
        bar.images = icons;
        bar.version = version;
    });
}

fn copy(icon: isize) -> isize {
    if icon == 0 {
        return 0;
    }
    unsafe {
        CopyIcon(HICON(icon as *mut _))
            .map(|h| h.0 as isize)
            .unwrap_or(0)
    }
}

fn destroy(icon: isize) {
    if icon != 0 {
        unsafe {
            let _ = DestroyIcon(HICON(icon as *mut _));
        }
    }
}

/// The window closed: forget its buttons.
pub fn forget(hwnd: isize) {
    with(|bars| {
        if let Some(bar) = bars.remove(&hwnd) {
            for b in bar.buttons {
                destroy(b.icon);
            }
            for i in bar.images {
                destroy(i);
            }
        }
    });
}

/// Forgets the buttons of windows that are gone (closed without a
/// "window destroyed" shell message).
pub fn prune() {
    let dead: Vec<isize> = with(|bars| {
        bars.keys()
            .copied()
            .filter(|h| unsafe { !IsWindow(Some(HWND(*h as *mut _))).as_bool() })
            .collect()
    })
    .unwrap_or_default();
    for h in dead {
        forget(h);
    }
}

/// The visible buttons of a window, in order.
pub fn buttons(hwnd: HWND) -> Vec<Button> {
    with(|bars| {
        let Some(bar) = bars.get(&(hwnd.0 as isize)) else {
            return Vec::new();
        };
        bar.buttons
            .iter()
            .filter(|b| b.flags & THBF_HIDDEN == 0)
            .map(|b| {
                let icon = if b.icon != 0 {
                    b.icon
                } else {
                    b.bitmap
                        .and_then(|i| bar.images.get(i as usize).copied())
                        .unwrap_or(0)
                };
                Button {
                    id: b.id,
                    icon,
                    key: (bar.version << 16)
                        ^ ((hwnd.0 as u64) << 3)
                        ^ b.id as u64
                        ^ 0x7B7B_0000_0000_0000,
                    tip: b.tip.clone(),
                    flags: b.flags,
                }
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Tells the app its button was clicked.
pub fn click(hwnd: HWND, id: u32) {
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_COMMAND,
            WPARAM((THBN_CLICKED << 16) | (id as usize & 0xFFFF)),
            LPARAM(0),
        );
    }
}
