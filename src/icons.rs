//! Icons as Direct2D bitmaps, loaded at the pixel size they are drawn at and cached.
//!
//! Every icon goes through one pipeline (`finish`): its pixels are read, their
//! alpha is checked (the shell hands out both straight and premultiplied
//! bitmaps, and treating straight alpha as premultiplied makes edges glow and
//! hidden pixels show as stray colors), a bigger image is shrunk once with a
//! high-quality filter, and the result becomes a premultiplied D2D bitmap.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Posted to the main window when the loader threads have icons ready
/// (`take_ready`).
pub const WM_BECKON_ICONS_READY: u32 = WM_APP + 73;

/// Most app/file icons kept before the cache starts over.
const MAX_BY_APP: usize = 512;

/// Programs that host other apps' windows: their own icon says nothing about
/// the window, so the window's icon is used first.
const HOSTS: &[&str] = &[
    "java.exe",
    "javaw.exe",
    "python.exe",
    "pythonw.exe",
    "mmc.exe",
    "rundll32.exe",
    "dllhost.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "applicationframehost.exe",
];

struct Cache {
    /// Identity of the Gfx the bitmaps belong to; a new device invalidates them.
    gfx_id: usize,
    wic: Option<IWICImagingFactory>,
    /// Window icons, by (window, pixel size).
    by_hwnd: HashMap<(isize, u32), Option<ID2D1Bitmap>>,
    /// App, file and exe icons, by "kind|size|name".
    by_app: HashMap<String, Slot>,
    /// Tray icons, by (a key that changes whenever the icon does, pixel size).
    by_key: HashMap<(u64, u32), Option<ID2D1Bitmap>>,
}

/// What the cache holds for a shell icon.
enum Slot {
    Ready(Option<ID2D1Bitmap>),
    /// Asked for on the loader thread; nothing to draw yet.
    Loading,
}

/// What asking for a shell icon gives.
enum Shell {
    Got(Option<ID2D1Bitmap>),
    /// It is being read in the background: draw without it for now, a
    /// repaint follows when it is there.
    Loading,
}

impl Shell {
    fn ready(self) -> Option<ID2D1Bitmap> {
        match self {
            Shell::Got(b) => b,
            Shell::Loading => None,
        }
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache { gfx_id: 0, wic: None, by_hwnd: HashMap::new(), by_app: HashMap::new(), by_key: HashMap::new() });
}

/// Runs `f` with the cache (cleared if the graphics device changed), the WIC
/// factory and the current Gfx.
fn with_cache<T>(
    f: impl FnOnce(&mut Cache, &IWICImagingFactory, &crate::render::Gfx) -> Option<T>,
) -> Option<T> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    CACHE.with(|c| {
        let mut c = c.try_borrow_mut().ok()?;
        if c.gfx_id != gfx_id {
            c.gfx_id = gfx_id;
            c.by_hwnd.clear();
            c.by_app.clear();
            c.by_key.clear();
        }
        if c.wic.is_none() {
            c.wic = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
            };
        }
        let wic = c.wic.clone()?;
        f(&mut c, &wic, &gfx)
    })
}

/// Icon for `hwnd`, `px` device pixels square, loaded once and cached.
/// None if the window has no usable icon.
pub fn for_window(hwnd: HWND, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| {
        let key = (hwnd.0 as isize, px);
        if let Some(b) = c.by_hwnd.get(&key) {
            return b.clone();
        }
        match load_window(c, hwnd, px, wic, gfx) {
            Shell::Got(bmp) => {
                c.by_hwnd.insert(key, bmp.clone());
                bmp
            }
            // Not kept: the next paint asks again and finds it.
            Shell::Loading => None,
        }
    })
}

/// The window says its title or icon changed: its cached icon is dropped so
/// the next paint reads it again (an app that swaps its icon kept the old
/// one until its window closed). At most once in five seconds per window,
/// since titles can change many times a second. True if an icon was dropped.
pub fn window_redrawn(hwnd: HWND) -> bool {
    use std::time::{Duration, Instant};
    thread_local! {
        static LAST: RefCell<HashMap<isize, Instant>> = RefCell::new(HashMap::new());
    }
    let key = hwnd.0 as isize;
    let cached = CACHE.with(|c| {
        c.try_borrow()
            .is_ok_and(|c| c.by_hwnd.keys().any(|(h, _)| *h == key))
    });
    if !cached {
        return false;
    }
    let due = LAST.with(|l| {
        let mut l = l.borrow_mut();
        if l.len() > 256 {
            l.clear();
        }
        let due = l
            .get(&key)
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if due {
            l.insert(key, Instant::now());
        }
        due
    });
    if !due {
        return false;
    }
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.by_hwnd.retain(|(h, _), _| *h != key);
        }
    });
    true
}

/// Bitmap for an icon handle we own, cached under `key` (change the key when
/// the icon changes). Shrunk to `px` pixels when the icon is bigger.
pub fn for_hicon(key: u64, icon: HICON, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| {
        if let Some(b) = c.by_key.get(&(key, px)) {
            return b.clone();
        }
        let bmp = hicon_bitmap(icon, px, wic, gfx);
        c.by_key.insert((key, px), bmp.clone());
        bmp
    })
}

/// Drops a cached tray icon bitmap (every size of it).
pub fn forget_key(key: u64) {
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.by_key.retain(|(k, _), _| *k != key);
        }
    });
}

/// Icon for an app in shell:AppsFolder, by its parsing name. Cached. The
/// first request for an icon gives None while it is read in the background
/// (see `parsing_cached`); every window that shows icons is repainted when
/// it arrives.
pub fn for_app(id: &str, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| {
        parsing_cached(c, &format!("shell:AppsFolder\\{id}"), true, px, wic, gfx).ready()
    })
}

/// Icon for anything the shell can parse: a file, folder, shortcut or shell: path.
/// `icon_only` false gives a thumbnail instead (pictures). Cached by text and size.
pub fn for_target(target: &str, icon_only: bool, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| parsing_cached(c, target, icon_only, px, wic, gfx).ready())
}

/// A shell icon from the cache. One that is not there yet is read on the
/// loader thread, never here: asking the shell for an icon can take seconds
/// (a file on a slow or unplugged network drive, a cold icon cache right
/// after sign-in, a picture's thumbnail), and this runs inside paints on the
/// thread that also runs the mouse and keyboard hooks.
fn parsing_cached(
    c: &mut Cache,
    name: &str,
    icon_only: bool,
    px: u32,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Shell {
    let key = key_of(name, icon_only, px);
    match c.by_app.get(&key) {
        Some(Slot::Ready(b)) => return Shell::Got(b.clone()),
        Some(Slot::Loading) => return Shell::Loading,
        None => {}
    }
    // Search results can name thousands of files: keep the cache bounded.
    // A quarter goes (whichever comes first), not all of it: emptying the
    // cache made every icon on screen load again at once.
    if c.by_app.len() >= MAX_BY_APP {
        let out: Vec<String> = c.by_app.keys().take(MAX_BY_APP / 4).cloned().collect();
        for k in out {
            c.by_app.remove(&k);
        }
    }
    let req = loader::Req {
        key,
        name: name.to_string(),
        icon_only,
        px,
    };
    match loader::request(req) {
        Ok(()) => {
            c.by_app.insert(key_of(name, icon_only, px), Slot::Loading);
            Shell::Loading
        }
        // No loader thread (or no window to tell): read it here, as before.
        Err(req) => {
            let bmp = load_parsing(name, icon_only, px, wic).and_then(|p| bitmap(&p, gfx));
            c.by_app.insert(req.key, Slot::Ready(bmp.clone()));
            Shell::Got(bmp)
        }
    }
}

fn key_of(name: &str, icon_only: bool, px: u32) -> String {
    format!("{}|{px}|{name}", if icon_only { "i" } else { "t" })
}

/// Puts the icons the loader thread has read into the cache. Some(true)
/// when there were any (everything that shows icons should repaint), None
/// when the cache could not be reached right now (try again shortly).
pub fn take_ready() -> Option<bool> {
    let done = loader::take_done();
    if done.is_empty() {
        return Some(false);
    }
    let mut done = Some(done);
    let stored = with_cache(|c, _wic, gfx| {
        for (key, pixels) in done.take()? {
            let bmp = pixels.and_then(|p| bitmap(&p, gfx));
            c.by_app.insert(key, Slot::Ready(bmp));
        }
        Some(())
    });
    if let Some(left) = done {
        loader::put_back(left);
    }
    stored.map(|()| true)
}

/// Reads shell icons off the UI thread.
mod loader {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};

    pub struct Req {
        pub key: String,
        pub name: String,
        pub icon_only: bool,
        pub px: u32,
    }

    type Done = Vec<(String, Option<Pixels>)>;

    static QUEUE: Mutex<VecDeque<Req>> = Mutex::new(VecDeque::new());
    static WAKE: Condvar = Condvar::new();
    static DONE: Mutex<Done> = Mutex::new(Vec::new());
    /// The main window has been told there are results and has not taken them yet.
    static TOLD: AtomicBool = AtomicBool::new(false);
    static NOTIFY: AtomicIsize = AtomicIsize::new(0);
    static STARTED: OnceLock<bool> = OnceLock::new();
    /// Two, so one icon that hangs (a dead network path) doesn't hold up
    /// the rest.
    const THREADS: usize = 2;

    /// Queues `req` for the loader threads. Gives it back when there is no
    /// loader (the caller then reads the icon itself).
    pub fn request(req: Req) -> Result<(), Req> {
        let main = crate::app::main_hwnd().0 as isize;
        if main == 0 {
            return Err(req);
        }
        NOTIFY.store(main, Ordering::Relaxed);
        let started = *STARTED.get_or_init(|| {
            (0..THREADS)
                .filter(|i| {
                    std::thread::Builder::new()
                        .name(format!("beckon-icons-{i}"))
                        .spawn(run)
                        .is_ok()
                })
                .count()
                > 0
        });
        if !started {
            return Err(req);
        }
        QUEUE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(req);
        WAKE.notify_one();
        Ok(())
    }

    pub fn take_done() -> Done {
        TOLD.store(false, Ordering::Release);
        std::mem::take(&mut *DONE.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn put_back(left: Done) {
        DONE.lock().unwrap_or_else(|e| e.into_inner()).extend(left);
    }

    fn run() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // Multithreaded, like Beckon's other shell workers: this thread
        // blocks between requests and never pumps messages, which a
        // single-threaded apartment would need it to.
        let wic: Option<IWICImagingFactory> = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
        };
        loop {
            let req = {
                let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(r) = q.pop_front() {
                        break r;
                    }
                    q = WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            };
            let pixels = wic
                .as_ref()
                .and_then(|wic| load_parsing(&req.name, req.icon_only, req.px, wic));
            DONE.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((req.key, pixels));
            if !TOLD.swap(true, Ordering::AcqRel) {
                let main = NOTIFY.load(Ordering::Relaxed);
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(main as *mut _)),
                        WM_BECKON_ICONS_READY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

/// Reads an icon (or thumbnail) from the shell as finished pixels. Runs on
/// a loader thread; nothing in it touches the graphics device.
fn load_parsing(name: &str, icon_only: bool, px: u32, wic: &IWICImagingFactory) -> Option<Pixels> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };
    unsafe {
        let path = windows::core::HSTRING::from(name);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&path, None).ok()?;
        // Icons: ask for the exact size, so the shell picks the frame the
        // app's designer drew for it (24 px for the taskbar at 100%) instead
        // of handing out a bigger one to shrink.
        let flags = if icon_only {
            SIIGBF_ICONONLY
        } else {
            SIIGBF_BIGGERSIZEOK
        };
        let size = px as i32;
        let hbmp = factory.GetImage(SIZE { cx: size, cy: size }, flags).ok()?;
        let result = (|| {
            // The label is only so WIC hands the bytes over untouched:
            // `pixels` checks which alpha they really carry.
            let src = wic
                .CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUsePremultipliedAlpha)
                .ok()?;
            pixels(&src.cast().ok()?, Alpha::Unknown, px, wic)
        })();
        let _ = DeleteObject(hbmp.into());
        result
    }
}

/// Drops icons of windows that no longer exist.
pub fn retain(alive: &[HWND]) {
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.by_hwnd
                .retain(|(h, _), _| alive.iter().any(|a| a.0 as isize == *h))
        }
    });
}

/// Picks a window's icon. The shell's icon for the app (by its app ID, else
/// its .exe) comes in every size and looks like the Windows taskbar's; the
/// window's own icon is usually one fixed 32 px image, so it is used first
/// only when the program is a host for other apps, and otherwise as a fallback.
fn load_window(
    c: &mut Cache,
    hwnd: HWND,
    px: u32,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Shell {
    let id = crate::appgroup::of_window(hwnd);
    // Store apps: the app's own process, not ApplicationFrameHost.
    let exe = exe_path(app_process_window(hwnd)).unwrap_or_default();
    let exe_name = exe.rsplit('\\').next().unwrap_or("").to_lowercase();
    let host = HOSTS.contains(&exe_name.as_str());
    let from_window = |wic: &IWICImagingFactory| {
        window_icon(hwnd, px).and_then(|icon| hicon_bitmap(icon, px, wic, gfx))
    };
    let from_exe = |c: &mut Cache, wic: &IWICImagingFactory| {
        if exe.is_empty() {
            Shell::Got(None)
        } else {
            parsing_cached(c, &exe, true, px, wic, gfx)
        }
    };
    // The shell's icon first, the window's own when the shell has none.
    // While the shell's is still being read the answer is "not yet", so
    // the window's icon is not shown (and kept) in its place.
    let shell_then_window = |c: &mut Cache, wic: &IWICImagingFactory| match from_exe(c, wic) {
        Shell::Got(None) => Shell::Got(from_window(wic)),
        other => other,
    };
    let window_then_shell = |c: &mut Cache, wic: &IWICImagingFactory| match from_window(wic) {
        Some(b) => Shell::Got(Some(b)),
        None => from_exe(c, wic),
    };
    if !id.aumid.is_empty() {
        // Installed web apps and packaged apps carry their own ID: the
        // shell knows their icon even when they share a browser's .exe.
        let app = format!("shell:AppsFolder\\{}", id.aumid);
        return match parsing_cached(c, &app, true, px, wic, gfx) {
            Shell::Got(None) => window_then_shell(c, wic),
            other => other,
        };
    }
    if host {
        return window_then_shell(c, wic);
    }
    shell_then_window(c, wic)
}

/// The icon the window publishes (not ours to destroy). Small windows icons
/// first when the target is small, so a 16 px image is not made from 32.
fn window_icon(hwnd: HWND, px: u32) -> Option<HICON> {
    let order = if px <= 20 {
        [ICON_SMALL2, ICON_BIG, ICON_SMALL]
    } else {
        [ICON_BIG, ICON_SMALL2, ICON_SMALL]
    };
    for kind in order {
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
    let classes = if px <= 20 {
        [GCLP_HICONSM, GCLP_HICON]
    } else {
        [GCLP_HICON, GCLP_HICONSM]
    };
    for idx in classes {
        let v = unsafe { GetClassLongPtrW(hwnd, idx) };
        if v != 0 {
            return Some(HICON(v as *mut _));
        }
    }
    None
}

unsafe extern "system" fn find_core_window(child: HWND, data: LPARAM) -> BOOL {
    if crate::util::class_name(child) == "Windows.UI.Core.CoreWindow" {
        *(data.0 as *mut HWND) = child;
        return BOOL(0);
    }
    BOOL(1)
}

/// Store apps live inside ApplicationFrameHost; their real process owns a child CoreWindow.
fn app_process_window(hwnd: HWND) -> HWND {
    if crate::util::class_name(hwnd) == "ApplicationFrameWindow" {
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
    crate::util::exe_of_pid(pid)
}

fn hicon_bitmap(
    icon: HICON,
    px: u32,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Option<ID2D1Bitmap> {
    // WIC turns the icon (and its mask, for icons without alpha) into
    // straight-alpha BGRA.
    let src = unsafe { wic.CreateBitmapFromHICON(icon) }.ok()?;
    finish(&src.cast().ok()?, Alpha::Straight, px, wic, gfx)
}

/// What alpha the source pixels carry.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Alpha {
    Straight,
    /// Labeled premultiplied, but the shell is not consistent: check.
    Unknown,
}

/// How a 32-bit BGRA buffer should be read.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Found {
    Straight,
    Premultiplied,
    /// Every alpha is 0: a bitmap with no alpha channel at all.
    NoAlpha,
}

/// Looks at the pixels: a color channel above its alpha is impossible in
/// premultiplied data, so such a buffer is straight alpha.
fn detect(px: &[u8]) -> Found {
    let mut any_alpha = false;
    let mut color_over_alpha = false;
    for p in px.chunks_exact(4) {
        let a = p[3];
        any_alpha |= a != 0;
        color_over_alpha |= p[0] > a || p[1] > a || p[2] > a;
    }
    if !any_alpha {
        Found::NoAlpha
    } else if color_over_alpha {
        Found::Straight
    } else {
        Found::Premultiplied
    }
}

/// Converts `buf` (BGRA, read as `found`) to premultiplied BGRA in place.
fn to_premultiplied(buf: &mut [u8], found: Found) {
    match found {
        Found::Premultiplied => {}
        Found::NoAlpha => buf.chunks_exact_mut(4).for_each(|p| p[3] = 255),
        Found::Straight => buf.chunks_exact_mut(4).for_each(|p| {
            let a = p[3] as u32;
            for ch in &mut p[..3] {
                *ch = ((*ch as u32 * a + 127) / 255) as u8;
            }
        }),
    }
}

/// Size that fits `w`x`h` inside `px`x`px`, keeping the aspect ratio.
fn fit(w: u32, h: u32, px: u32) -> (u32, u32) {
    if w <= px && h <= px {
        return (w, h);
    }
    if w >= h {
        (
            px,
            ((h as u64 * px as u64 + w as u64 / 2) / w as u64).max(1) as u32,
        )
    } else {
        (
            ((w as u64 * px as u64 + h as u64 / 2) / h as u64).max(1) as u32,
            px,
        )
    }
}

/// Reads `src`, fixes its alpha, shrinks it to fit `px` and makes the D2D bitmap.
fn finish(
    src: &IWICBitmapSource,
    alpha: Alpha,
    px: u32,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Option<ID2D1Bitmap> {
    bitmap(&pixels(src, alpha, px, wic)?, gfx)
}

/// An icon's finished pixels: premultiplied BGRA, already at its drawn size.
struct Pixels {
    w: u32,
    h: u32,
    buf: Vec<u8>,
}

/// Reads `src`, fixes its alpha and shrinks it to fit `px`. Needs no
/// graphics device, so it can run on any thread.
fn pixels(
    src: &IWICBitmapSource,
    alpha: Alpha,
    px: u32,
    wic: &IWICImagingFactory,
) -> Option<Pixels> {
    unsafe {
        let (mut w, mut h) = (0u32, 0u32);
        src.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return None;
        }
        let format = src.GetPixelFormat().ok()?;
        let is_32 = format == GUID_WICPixelFormat32bppPBGRA
            || format == GUID_WICPixelFormat32bppBGRA
            || format == GUID_WICPixelFormat32bppBGR;
        // Anything else (palette, 24-bit) goes through WIC to premultiplied BGRA.
        let mut buf = vec![0u8; (w * h * 4) as usize];
        if is_32 {
            src.CopyPixels(std::ptr::null(), w * 4, &mut buf).ok()?;
            let found = if format == GUID_WICPixelFormat32bppBGR {
                Found::NoAlpha
            } else if alpha == Alpha::Straight {
                // WIC's straight output may still be an icon with no alpha
                // at all (its mask already applied as 0/255): fine either way.
                Found::Straight
            } else {
                detect(&buf)
            };
            to_premultiplied(&mut buf, found);
        } else {
            let conv = wic.CreateFormatConverter().ok()?;
            conv.Initialize(
                src,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )
            .ok()?;
            conv.CopyPixels(std::ptr::null(), w * 4, &mut buf).ok()?;
        }
        let (nw, nh) = fit(w, h, px);
        if (nw, nh) != (w, h) {
            // Shrink once, in premultiplied space so edges don't darken.
            let mem = wic
                .CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &buf)
                .ok()?;
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&mem, nw, nh, WICBitmapInterpolationModeHighQualityCubic)
                .ok()?;
            let mut out = vec![0u8; (nw * nh * 4) as usize];
            scaler.CopyPixels(std::ptr::null(), nw * 4, &mut out).ok()?;
            buf = out;
            w = nw;
            h = nh;
        }
        Some(Pixels { w, h, buf })
    }
}

/// The D2D bitmap for finished pixels.
fn bitmap(p: &Pixels, gfx: &crate::render::Gfx) -> Option<ID2D1Bitmap> {
    let (w, h, buf) = (p.w, p.h, &p.buf);
    unsafe {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        gfx.dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: w,
                    height: h,
                },
                Some(buf.as_ptr() as *const _),
                w * 4,
                &props,
            )
            .ok()
            .and_then(|b| b.cast().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_straight_alpha() {
        // Bright edge pixel at half alpha: impossible when premultiplied.
        let px = [255, 255, 255, 128, 0, 0, 0, 0];
        assert_eq!(detect(&px), Found::Straight);
        // Hidden green pixel under alpha 0 (Brave's stray pixels).
        let px = [0, 200, 0, 0, 10, 10, 10, 255];
        assert_eq!(detect(&px), Found::Straight);
    }

    #[test]
    fn detects_premultiplied_and_no_alpha() {
        let px = [100, 100, 100, 128, 0, 0, 0, 0, 20, 30, 40, 255];
        assert_eq!(detect(&px), Found::Premultiplied);
        let px = [100, 100, 100, 0, 5, 6, 7, 0];
        assert_eq!(detect(&px), Found::NoAlpha);
    }

    #[test]
    fn premultiplies() {
        let mut px = [255, 128, 0, 128, 0, 200, 0, 0];
        to_premultiplied(&mut px, Found::Straight);
        assert_eq!(px, [128, 64, 0, 128, 0, 0, 0, 0]);
        let mut px = [1, 2, 3, 0];
        to_premultiplied(&mut px, Found::NoAlpha);
        assert_eq!(px, [1, 2, 3, 255]);
    }

    #[test]
    fn fits_inside() {
        assert_eq!(fit(32, 32, 24), (24, 24));
        assert_eq!(fit(16, 16, 24), (16, 16));
        assert_eq!(fit(256, 128, 24), (24, 12));
        assert_eq!(fit(100, 300, 30), (10, 30));
    }
}
