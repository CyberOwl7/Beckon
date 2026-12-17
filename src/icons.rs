//! Window icons as Direct2D bitmaps, cached per window.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Most app/file icons kept before the cache starts over.
const MAX_BY_APP: usize = 512;

struct Cache {
    /// Identity of the Gfx the bitmaps belong to; a new device invalidates them.
    gfx_id: usize,
    wic: Option<IWICImagingFactory>,
    by_hwnd: HashMap<isize, Option<ID2D1Bitmap>>,
    by_app: HashMap<String, Option<ID2D1Bitmap>>,
    /// Tray icons, by a key that changes whenever the icon does.
    by_key: HashMap<u64, Option<ID2D1Bitmap>>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache { gfx_id: 0, wic: None, by_hwnd: HashMap::new(), by_app: HashMap::new(), by_key: HashMap::new() });
}

/// Icon for `hwnd`, loaded once and cached. None if the window has no usable icon.
pub fn for_window(hwnd: HWND) -> Option<ID2D1Bitmap> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.gfx_id != gfx_id {
            c.gfx_id = gfx_id;
            c.by_hwnd.clear();
            c.by_app.clear();
            c.by_key.clear();
        }
        if let Some(b) = c.by_hwnd.get(&(hwnd.0 as isize)) {
            return b.clone();
        }
        if c.wic.is_none() {
            c.wic = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        let bmp = c.wic.as_ref().and_then(|wic| load(hwnd, wic, &gfx));
        c.by_hwnd.insert(hwnd.0 as isize, bmp.clone());
        bmp
    })
}

/// Bitmap for an icon handle we own, cached under `key` (change the key when the icon changes).
pub fn for_hicon(key: u64, icon: HICON) -> Option<ID2D1Bitmap> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.gfx_id != gfx_id {
            c.gfx_id = gfx_id;
            c.by_hwnd.clear();
            c.by_app.clear();
            c.by_key.clear();
        }
        if let Some(b) = c.by_key.get(&key) {
            return b.clone();
        }
        if c.wic.is_none() {
            c.wic = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        let bmp = c.wic.as_ref().and_then(|wic| to_bitmap(icon, wic, &gfx));
        c.by_key.insert(key, bmp.clone());
        bmp
    })
}

/// Drops a cached tray icon bitmap.
pub fn forget_key(key: u64) {
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.by_key.remove(&key);
        }
    });
}

/// Icon for an app in shell:AppsFolder, by its parsing name. Cached.
pub fn for_app(id: &str) -> Option<ID2D1Bitmap> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.gfx_id != gfx_id {
            c.gfx_id = gfx_id;
            c.by_hwnd.clear();
            c.by_app.clear();
            c.by_key.clear();
        }
        if let Some(b) = c.by_app.get(id) {
            return b.clone();
        }
        if c.wic.is_none() {
            c.wic = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        let bmp = c
            .wic
            .as_ref()
            .and_then(|wic| load_parsing(&format!("shell:AppsFolder\\{id}"), true, wic, &gfx));
        c.by_app.insert(id.to_string(), bmp.clone());
        bmp
    })
}

/// Icon for anything the shell can parse: a file, folder, shortcut or shell: path.
/// `icon_only` false gives a thumbnail instead (pictures). Cached by text.
pub fn for_target(target: &str, icon_only: bool) -> Option<ID2D1Bitmap> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    let key = format!("{}|{target}", if icon_only { "i" } else { "t" });
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.gfx_id != gfx_id {
            c.gfx_id = gfx_id;
            c.by_hwnd.clear();
            c.by_app.clear();
            c.by_key.clear();
        }
        if let Some(b) = c.by_app.get(&key) {
            return b.clone();
        }
        if c.wic.is_none() {
            c.wic = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        let bmp = c
            .wic
            .as_ref()
            .and_then(|wic| load_parsing(target, icon_only, wic, &gfx));
        // Search results can name thousands of files: keep the cache bounded.
        if c.by_app.len() >= MAX_BY_APP {
            c.by_app.clear();
        }
        c.by_app.insert(key, bmp.clone());
        bmp
    })
}

fn load_parsing(
    name: &str,
    icon_only: bool,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Option<ID2D1Bitmap> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };
    unsafe {
        let path = windows::core::HSTRING::from(name);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&path, None).ok()?;
        let flags = if icon_only {
            SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK
        } else {
            SIIGBF_BIGGERSIZEOK
        };
        let size = if icon_only { 32 } else { 96 };
        let hbmp = factory.GetImage(SIZE { cx: size, cy: size }, flags).ok()?;
        let result = (|| {
            let src = wic
                .CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUsePremultipliedAlpha)
                .ok()?;
            let conv = wic.CreateFormatConverter().ok()?;
            conv.Initialize(
                &src,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )
            .ok()?;
            gfx.dc
                .CreateBitmapFromWicBitmap(&conv, None)
                .ok()
                .and_then(|b| b.cast().ok())
        })();
        let _ = DeleteObject(hbmp.into());
        result
    }
}

/// Drops icons of windows that no longer exist.
pub fn retain(alive: &[HWND]) {
    CACHE.with(|c| {
        c.borrow_mut()
            .by_hwnd
            .retain(|h, _| alive.iter().any(|a| a.0 as isize == *h))
    });
}

fn load(hwnd: HWND, wic: &IWICImagingFactory, gfx: &crate::render::Gfx) -> Option<ID2D1Bitmap> {
    // 1. The icon the window itself publishes (not ours to destroy).
    if let Some(icon) = window_icon(hwnd) {
        if let Some(b) = to_bitmap(icon, wic, gfx) {
            return Some(b);
        }
    }
    // 2. The icon of the program's .exe (ours to destroy).
    let path = exe_path(app_process_window(hwnd))?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            windows::core::PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let b = to_bitmap(info.hIcon, wic, gfx);
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    b
}

fn window_icon(hwnd: HWND) -> Option<HICON> {
    for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let mut result = 0usize;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(96),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                100,
                Some(&mut result),
            )
        };
        if sent.0 != 0 && result != 0 {
            return Some(HICON(result as *mut _));
        }
    }
    for idx in [GCLP_HICON, GCLP_HICONSM] {
        let v = unsafe { GetClassLongPtrW(hwnd, idx) };
        if v != 0 {
            return Some(HICON(v as *mut _));
        }
    }
    None
}

unsafe extern "system" fn find_core_window(child: HWND, data: LPARAM) -> BOOL {
    let mut buf = [0u16; 64];
    let n = GetClassNameW(child, &mut buf) as usize;
    if String::from_utf16_lossy(&buf[..n]) == "Windows.UI.Core.CoreWindow" {
        *(data.0 as *mut HWND) = child;
        return BOOL(0);
    }
    BOOL(1)
}

/// Store apps live inside ApplicationFrameHost; their real process owns a child CoreWindow.
fn app_process_window(hwnd: HWND) -> HWND {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if String::from_utf16_lossy(&buf[..n]) == "ApplicationFrameWindow" {
        let mut core = HWND::default();
        unsafe {
            let _ = EnumChildWindows(
                Some(hwnd),
                Some(find_core_window),
                LPARAM(&mut core as *mut _ as isize),
            );
        }
        if !core.is_invalid() {
            return core;
        }
    }
    hwnd
}

pub fn exe_path(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn to_bitmap(
    icon: HICON,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Option<ID2D1Bitmap> {
    unsafe {
        let src = wic.CreateBitmapFromHICON(icon).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &src,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )
        .ok()?;
        gfx.dc
            .CreateBitmapFromWicBitmap(&conv, None)
            .ok()
            .and_then(|b| b.cast().ok())
    }
}
