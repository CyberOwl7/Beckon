//! Icons as Direct2D bitmaps, loaded at the pixel size they are drawn at and cached.
//!
//! Every icon goes through one pipeline (`pixels`): its pixels are read, their
//! alpha is checked (the shell hands out both straight and premultiplied
//! bitmaps, and treating straight alpha as premultiplied makes edges glow and
//! hidden pixels show as stray colors), a bigger image is shrunk once with a
//! high-quality filter, and the result becomes a premultiplied D2D bitmap.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::core::{Interface, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Posted to the main window when the loader threads have icons ready
/// (`take_ready`).
pub const WM_BECKON_ICONS_READY: u32 = WM_APP + 73;

/// An icon the loader threads gave up on is asked for again by the first
/// paint after this long.
const ASK_AGAIN: Duration = Duration::from_secs(120);
/// The same when it was not the shell's fault, and for windows that showed no
/// icon at all.
const ASK_AGAIN_SOON: Duration = Duration::from_secs(5);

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
    by_hwnd: HashMap<(isize, u32), WindowIcon>,
    /// App, file and exe icons, by "kind|size|name".
    by_app: HashMap<String, Slot>,
    /// Tray icons, by (a key that changes whenever the icon does, pixel size).
    by_key: HashMap<(u64, u32), ID2D1Bitmap>,
    /// The symbol of Beckon's settings, by (color as RGB, pixel size).
    gears: HashMap<([u8; 3], u32), ID2D1Bitmap>,
}

/// A shell icon, in the cache and as asked for. A failure is never final: the
/// shell can fail once for an icon it has no trouble with a moment later.
#[derive(Clone)]
enum Slot {
    Ready(ID2D1Bitmap),
    /// It is being read in the background: draw without it for now, a
    /// repaint follows when it is there.
    Loading,
    /// The shell gave none. The loader threads keep trying for a while (a
    /// repaint follows if that works); a paint after this moment asks anew.
    Failed(Instant),
}

impl Slot {
    fn ready(self) -> Option<ID2D1Bitmap> {
        match self {
            Slot::Ready(b) => Some(b),
            Slot::Loading | Slot::Failed(_) => None,
        }
    }
}

/// A window's icon in the cache.
struct WindowIcon {
    bmp: Option<ID2D1Bitmap>,
    /// The shell's icon failed and this is what there was instead: dropped
    /// when the shell's arrives after all.
    stand_in: bool,
    at: Instant,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache { gfx_id: 0, wic: None, by_hwnd: HashMap::new(), by_app: HashMap::new(), by_key: HashMap::new(), gears: HashMap::new() });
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
            c.gears.clear();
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
    // Its program is Beckon, which has no icon the shell could give.
    if let Some(accent) = crate::settings::icon_color(hwnd) {
        return gear(accent, px);
    }
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| {
        let key = (hwnd.0 as isize, px);
        if let Some(w) = c.by_hwnd.get(&key) {
            if w.bmp.is_some() || w.at.elapsed() < ASK_AGAIN_SOON {
                return w.bmp.clone();
            }
        }
        // None is not kept: the next paint asks again and finds it.
        let icon = load_window(c, hwnd, px, wic, gfx)?;
        let bmp = icon.bmp.clone();
        c.by_hwnd.insert(key, icon);
        bmp
    })
}

/// The symbol of Beckon's settings in the color of `c`, without its alpha.
pub fn gear(c: crate::render::Rgba, px: u32) -> Option<ID2D1Bitmap> {
    /// Sizes and colors kept: there are only a few at a time.
    const MOST: usize = 32;
    let px = px.clamp(8, 256);
    let rgb = [c.0, c.1, c.2].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
    with_cache(|cache, _, gfx| {
        if let Some(b) = cache.gears.get(&(rgb, px)) {
            return Some(b.clone());
        }
        let b = gfx.bitmap_from_bgra(px, px, &crate::gear::pixels(px, c, true))?;
        if cache.gears.len() >= MOST {
            cache.gears.clear();
        }
        cache.gears.insert((rgb, px), b.clone());
        Some(b)
    })
}

/// How often a window's icon is read again at most: titles can change many
/// times a second, and Windows reports both the same way.
const REREAD: Duration = Duration::from_secs(5);

thread_local! {
    /// When each window's icon was last dropped by `window_redrawn`.
    static DROPPED: RefCell<HashMap<isize, Instant>> = RefCell::new(HashMap::new());
    /// Windows that changed again too soon after that, and the timer that
    /// drops their icons (0: none).
    static LATER: RefCell<(Vec<isize>, usize)> = const { RefCell::new((Vec::new(), 0)) };
}

/// The window says its title or icon changed: its cached icon is dropped so
/// the next paint reads it again (an app that swaps its icon kept the old
/// one until its window closed). Within five seconds of the last time, that
/// happens when they are over. True if an icon was dropped now.
pub fn window_redrawn(hwnd: HWND) -> bool {
    let key = hwnd.0 as isize;
    let cached = CACHE.with(|c| {
        c.try_borrow()
            .is_ok_and(|c| c.by_hwnd.keys().any(|(h, _)| *h == key))
    });
    if !cached {
        return false;
    }
    let left = DROPPED.with(|d| {
        d.borrow()
            .get(&key)
            .and_then(|t| REREAD.checked_sub(t.elapsed()))
    });
    match left {
        Some(left) => {
            LATER.with(|l| {
                let mut l = l.borrow_mut();
                if !l.0.contains(&key) {
                    l.0.push(key);
                }
                if l.1 == 0 {
                    let ms = left.as_millis() as u32 + 1;
                    l.1 = unsafe { SetTimer(None, 0, ms, Some(redrawn_later)) };
                }
            });
            false
        }
        None => {
            drop_window_icon(key);
            true
        }
    }
}

fn drop_window_icon(key: isize) {
    DROPPED.with(|d| {
        let mut d = d.borrow_mut();
        d.retain(|_, t| t.elapsed() < REREAD);
        d.insert(key, Instant::now());
    });
    CACHE.with(|c| {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.by_hwnd.retain(|(h, _), _| *h != key);
        }
    });
}

unsafe extern "system" fn redrawn_later(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    let (keys, _) = LATER.with(|l| l.take());
    for key in keys {
        drop_window_icon(key);
    }
    crate::bar::repaint_all();
}

/// Bitmap for an icon handle we own, cached under `key` (change the key when
/// the icon changes). Shrunk to `px` pixels when the icon is bigger.
pub fn for_hicon(key: u64, icon: HICON, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| {
        if let Some(b) = c.by_key.get(&(key, px)) {
            return Some(b.clone());
        }
        // A failure is not kept: the next paint tries again.
        let bmp = hicon_bitmap(icon, px, wic, gfx)?;
        c.by_key.insert((key, px), bmp.clone());
        Some(bmp)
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

/// Icon for anything the shell can parse: a file, folder, shortcut or shell: path.
/// `icon_only` false gives a thumbnail instead (pictures). Cached by text and size. The
/// first request for an icon gives None while it is read in the background
/// (see `parsing_cached`); every window that shows icons is repainted when
/// it arrives.
pub fn for_target(target: &str, icon_only: bool, px: u32) -> Option<ID2D1Bitmap> {
    let px = px.clamp(8, 256);
    with_cache(|c, wic, gfx| parsing_cached(c, target, icon_only, px, wic, gfx).ready())
}

/// The icon of a shortcut in a pin, folder or group. None for a web page, which
/// has none of its own, and while it is read.
pub fn for_shortcut(target: &str, px: u32) -> Option<ID2D1Bitmap> {
    if target.is_empty() || crate::pins::is_url(target) {
        return None;
    }
    for_target(target, true, px)
}

/// What a shortcut without an icon shows: a globe for a web page, else a page.
pub fn shortcut_glyph(target: &str) -> char {
    if crate::pins::is_url(target) {
        '\u{E774}'
    } else {
        '\u{E8A5}'
    }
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
) -> Slot {
    let key = format!("{}|{px}|{name}", if icon_only { "i" } else { "t" });
    let failed = matches!(c.by_app.get(&key), Some(Slot::Failed(_)));
    match c.by_app.get(&key) {
        Some(Slot::Failed(again)) if Instant::now() >= *again => {}
        Some(slot) => {
            if matches!(slot, Slot::Loading) {
                loader::nudge();
            }
            return slot.clone();
        }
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
        key: key.clone(),
        name: name.to_string(),
        icon_only,
        px,
        tries: 0,
    };
    let slot = if loader::request(req) {
        if failed {
            // Whatever stands in for it stays until there is something better.
            Slot::Failed(Instant::now() + ASK_AGAIN)
        } else {
            Slot::Loading
        }
    } else {
        // No loader thread (or no window to tell): read it here, as before.
        load_parsing(name, icon_only, px, wic)
            .ok()
            .and_then(|p| bitmap(&p, gfx))
            .map_or_else(
                || Slot::Failed(Instant::now() + ASK_AGAIN_SOON),
                Slot::Ready,
            )
    };
    c.by_app.insert(key, slot.clone());
    slot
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
            let slot = match pixels {
                None => Slot::Failed(Instant::now() + ASK_AGAIN),
                Some(p) => bitmap(&p, gfx).map_or_else(
                    || Slot::Failed(Instant::now() + ASK_AGAIN_SOON),
                    Slot::Ready,
                ),
            };
            let good = matches!(slot, Slot::Ready(_));
            let before = c.by_app.insert(key, slot);
            if good && matches!(before, Some(Slot::Failed(_))) {
                // Windows that made do without it read theirs again.
                c.by_hwnd.retain(|_, w| !w.stand_in);
            }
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
    use std::sync::{Condvar, Mutex, MutexGuard};

    pub struct Req {
        pub key: String,
        pub name: String,
        pub icon_only: bool,
        pub px: u32,
        /// How often it has failed so far.
        pub tries: usize,
    }

    type Done = Vec<(String, Option<Pixels>)>;

    struct Work {
        queue: VecDeque<Req>,
        /// Failed ones, and when to try them again.
        later: Vec<(Instant, Req)>,
        /// Per loader thread: since when it has been reading its current icon.
        busy: Vec<Option<Instant>>,
    }

    static WORK: Mutex<Work> = Mutex::new(Work {
        queue: VecDeque::new(),
        later: Vec::new(),
        busy: Vec::new(),
    });
    static WAKE: Condvar = Condvar::new();
    static DONE: Mutex<Done> = Mutex::new(Vec::new());
    /// The main window has been told there are results and has not taken them yet.
    static TOLD: AtomicBool = AtomicBool::new(false);
    static NOTIFY: AtomicIsize = AtomicIsize::new(0);
    /// Two, so one icon that hangs (a dead network path) doesn't hold up
    /// the rest.
    const THREADS: usize = 2;
    /// When all of them hang, others take over, up to this many in all.
    const MAX_THREADS: usize = 6;
    const HUNG: Duration = Duration::from_secs(3);

    /// The waits between tries of an icon the shell failed to give.
    const RETRY: [Duration; 6] = [
        Duration::from_millis(250),
        Duration::from_secs(1),
        Duration::from_secs(3),
        Duration::from_secs(10),
        Duration::from_secs(30),
        Duration::from_secs(60),
    ];

    /// When to try again after failure number `tries` + 1, which took `took`.
    /// None: not any more. Slow failures (a network path that is gone) are
    /// not repeated: they would keep the threads from the other icons.
    pub(super) fn retry_after(tries: usize, took: Duration) -> Option<Duration> {
        if took >= Duration::from_secs(1) {
            return None;
        }
        RETRY.get(tries).copied()
    }

    fn work() -> MutexGuard<'static, Work> {
        WORK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues `req` for the loader threads. False when there is no loader
    /// (the caller then reads the icon itself).
    pub fn request(req: Req) -> bool {
        let main = crate::app::main_hwnd().0 as isize;
        if main == 0 {
            return false;
        }
        NOTIFY.store(main, Ordering::Relaxed);
        let mut w = work();
        while w.busy.len() < THREADS && spawn(&mut w) {}
        if w.busy.is_empty() {
            return false;
        }
        w.later.retain(|(_, r)| r.key != req.key);
        if !w.queue.iter().any(|r| r.key == req.key) {
            w.queue.push_back(req);
        }
        relieve(&mut w);
        WAKE.notify_one();
        true
    }

    /// An icon is still being waited for: makes sure some thread can get to it.
    pub fn nudge() {
        relieve(&mut work());
    }

    /// Starts another thread when all of them have been stuck for a while.
    fn relieve(w: &mut Work) {
        let stuck = w
            .busy
            .iter()
            .all(|b| b.is_some_and(|since| since.elapsed() >= HUNG));
        if stuck && !w.queue.is_empty() && w.busy.len() < MAX_THREADS && spawn(w) {
            tracing::warn!(threads = w.busy.len(), "icon loaders hang, started another");
        }
    }

    fn spawn(w: &mut Work) -> bool {
        let i = w.busy.len();
        let ok = std::thread::Builder::new()
            .name(format!("beckon-icons-{i}"))
            .spawn(move || run(i))
            .is_ok();
        if ok {
            w.busy.push(None);
        }
        ok
    }

    pub fn take_done() -> Done {
        TOLD.store(false, Ordering::Release);
        std::mem::take(&mut *DONE.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn put_back(left: Done) {
        DONE.lock().unwrap_or_else(|e| e.into_inner()).extend(left);
    }

    /// The next icon to read; waits until there is one.
    fn next(i: usize) -> Req {
        let mut w = work();
        w.busy[i] = None;
        loop {
            let now = Instant::now();
            let due = w.later.iter().position(|(at, _)| *at <= now);
            let req = match w.queue.pop_front() {
                Some(r) => Some(r),
                None => due.map(|n| w.later.swap_remove(n).1),
            };
            if let Some(r) = req {
                w.busy[i] = Some(now);
                return r;
            }
            w = match w.later.iter().map(|(at, _)| *at).min() {
                Some(at) => {
                    WAKE.wait_timeout(w, at.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => WAKE.wait(w).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    fn run(i: usize) {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // Multithreaded, like Beckon's other shell workers: this thread
        // blocks between requests and never pumps messages, which a
        // single-threaded apartment would need it to.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut wic: Option<IWICImagingFactory> = None;
        loop {
            let mut req = next(i);
            let start = Instant::now();
            if wic.is_none() {
                wic = unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
                };
            }
            // A panic must not end the thread and leave the icon "loading".
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &wic {
                Some(wic) => load_parsing(&req.name, req.icon_only, req.px, wic),
                None => Err("no imaging factory".to_string()),
            }))
            .unwrap_or_else(|_| Err("panicked".to_string()));
            match read {
                Ok(p) => {
                    if req.tries > 0 {
                        tracing::info!(name = req.name, tries = req.tries, "icon read after all");
                    }
                    tell(req.key, Some(p));
                }
                Err(e) => {
                    if req.tries == 0 {
                        tracing::warn!(name = req.name, "no icon from the shell: {e}");
                        // So a window's own icon can stand in meanwhile.
                        tell(req.key.clone(), None);
                    }
                    if let Some(wait) = retry_after(req.tries, start.elapsed()) {
                        req.tries += 1;
                        work().later.push((Instant::now() + wait, req));
                        // The other thread may get to it first.
                        WAKE.notify_one();
                    }
                }
            }
        }
    }

    /// Hands a result to the main window.
    fn tell(key: String, pixels: Option<Pixels>) {
        DONE.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((key, pixels));
        if !TOLD.swap(true, Ordering::AcqRel) {
            let main = NOTIFY.load(Ordering::Relaxed);
            let posted = unsafe {
                PostMessageW(
                    Some(HWND(main as *mut _)),
                    WM_BECKON_ICONS_READY,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
            if posted.is_err() {
                // The next result tells it again.
                TOLD.store(false, Ordering::Release);
            }
        }
    }
}

/// Reads an icon (or thumbnail) as finished pixels: from the shell, or for a
/// program straight from its file when the shell fails. The error says what
/// the shell answered. Runs on a loader thread; nothing in it touches the
/// graphics device.
fn load_parsing(
    name: &str,
    icon_only: bool,
    px: u32,
    wic: &IWICImagingFactory,
) -> Result<Pixels, String> {
    load_shell(name, icon_only, px, wic).or_else(|e| {
        let own = icon_only
            .then(|| crate::appgroup::target_exe(name))
            .flatten()
            .and_then(|exe| load_exe(&exe, px, wic));
        match own {
            Some(p) => {
                tracing::info!(
                    name,
                    "icon read from the program file, the shell failed: {e}"
                );
                Ok(p)
            }
            None => Err(e),
        }
    })
}

fn load_shell(
    name: &str,
    icon_only: bool,
    px: u32,
    wic: &IWICImagingFactory,
) -> Result<Pixels, String> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{DeleteObject, HPALETTE};
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
    };
    unsafe {
        let path = windows::core::HSTRING::from(name);
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&path, None).map_err(|e| format!("item: {e}"))?;
        // Icons: ask for the exact size, so the shell picks the frame the
        // app's designer drew for it (24 px for the taskbar at 100%) instead
        // of handing out a bigger one to shrink.
        let flags = if icon_only {
            SIIGBF_ICONONLY
        } else {
            SIIGBF_BIGGERSIZEOK
        };
        let size = px as i32;
        let hbmp = factory
            .GetImage(SIZE { cx: size, cy: size }, flags)
            .map_err(|e| format!("image: {e}"))?;
        let result = (|| {
            // The label is only so WIC hands the bytes over untouched:
            // `pixels` checks which alpha they really carry.
            let src = wic
                .CreateBitmapFromHBITMAP(hbmp, HPALETTE::default(), WICBitmapUsePremultipliedAlpha)
                .ok()?;
            pixels(&src.cast().ok()?, Alpha::Unknown, px, wic)
        })();
        let _ = DeleteObject(hbmp.into());
        let p = result.ok_or("unreadable image")?;
        if icon_only && is_empty(&p.buf) {
            return Err("empty image".to_string());
        }
        Ok(p)
    }
}

/// A program's first icon, read from its file without the shell.
fn load_exe(exe: &str, px: u32, wic: &IWICImagingFactory) -> Option<Pixels> {
    let mut path = [0u16; 260];
    let name: Vec<u16> = exe.encode_utf16().collect();
    if name.len() >= path.len() {
        return None;
    }
    path[..name.len()].copy_from_slice(&name);
    unsafe {
        let mut icons = [HICON::default()];
        let size = px as i32;
        let n = PrivateExtractIconsW(&path, 0, size, size, Some(&mut icons), None, 0);
        // u32::MAX: the file was not found.
        if n == 0 || n == u32::MAX || icons[0].is_invalid() {
            return None;
        }
        let p = wic
            .CreateBitmapFromHICON(icons[0])
            .and_then(|b| b.cast())
            .ok()
            .and_then(|src| pixels(&src, Alpha::Straight, px, wic));
        let _ = DestroyIcon(icons[0]);
        p.filter(|p| !is_empty(&p.buf))
    }
}

/// Nothing is drawn in `buf` (BGRA): every pixel is transparent, or all of it
/// is plain black (how an empty bitmap without alpha comes out).
fn is_empty(buf: &[u8]) -> bool {
    let first = buf.get(3).copied().unwrap_or(0);
    buf.chunks_exact(4)
        .all(|p| p[..3] == [0, 0, 0] && p[3] == first)
        && matches!(first, 0 | 255)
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
/// None while the shell's is still being read, so the window's icon is not
/// shown (and kept) in its place.
fn load_window(
    c: &mut Cache,
    hwnd: HWND,
    px: u32,
    wic: &IWICImagingFactory,
    gfx: &crate::render::Gfx,
) -> Option<WindowIcon> {
    let icon = |bmp, stand_in| {
        Some(WindowIcon {
            bmp,
            stand_in,
            at: Instant::now(),
        })
    };
    let id = crate::appgroup::of_window(hwnd);
    // Store apps: the app's own process, not ApplicationFrameHost.
    let exe = exe_path(app_process_window(hwnd)).unwrap_or_default();
    let exe_name = exe.rsplit('\\').next().unwrap_or("").to_lowercase();
    let from_window = || window_icon(hwnd, px).and_then(|icon| hicon_bitmap(icon, px, wic, gfx));
    let from_exe = |c: &mut Cache| {
        if exe.is_empty() {
            Slot::Failed(Instant::now())
        } else {
            parsing_cached(c, &exe, true, px, wic, gfx)
        }
    };
    let has_id = !id.aumid.is_empty();
    if has_id {
        // Installed web apps and packaged apps carry their own ID: the
        // shell knows their icon even when they share a browser's .exe.
        let app = format!("shell:AppsFolder\\{}", id.aumid);
        match parsing_cached(c, &app, true, px, wic, gfx) {
            Slot::Ready(b) => return icon(Some(b), false),
            Slot::Loading => return None,
            Slot::Failed(_) => {}
        }
    }
    if has_id || HOSTS.contains(&exe_name.as_str()) {
        // The window's own icon, then its program's.
        if let Some(b) = from_window() {
            return icon(Some(b), has_id);
        }
        return match from_exe(c) {
            Slot::Loading => None,
            other => icon(other.ready(), true),
        };
    }
    // The shell's icon first, the window's own when the shell has none.
    match from_exe(c) {
        Slot::Ready(b) => icon(Some(b), false),
        Slot::Loading => None,
        Slot::Failed(_) => icon(from_window(), true),
    }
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
pub fn app_process_window(hwnd: HWND) -> HWND {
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
    let pid = crate::util::pid_of(hwnd);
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
    let px = pixels(&src.cast().ok()?, Alpha::Straight, px, wic)?;
    bitmap(&px, gfx)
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
    gfx.bitmap_from_bgra(p.w, p.h, &p.buf)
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
    fn tells_empty_images() {
        assert!(is_empty(&[0; 16]));
        assert!(is_empty(&[0, 0, 0, 255, 0, 0, 0, 255]));
        assert!(!is_empty(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(!is_empty(&[0, 0, 0, 0, 1, 0, 0, 1]));
    }

    #[test]
    fn retries_quick_failures_only() {
        let quick = Duration::from_millis(5);
        assert!(loader::retry_after(0, quick).unwrap() < Duration::from_secs(1));
        assert!(loader::retry_after(5, quick).is_some());
        assert!(loader::retry_after(6, quick).is_none());
        assert!(loader::retry_after(0, Duration::from_secs(20)).is_none());
    }

    #[test]
    fn reads_a_program_icon_without_the_shell() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let wic: IWICImagingFactory = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap()
        };
        let exe = format!("{}\\regedit.exe", std::env::var("SystemRoot").unwrap());
        let p = load_exe(&exe, 24, &wic).expect("icon");
        assert_eq!((p.w, p.h), (24, 24));
        assert!(load_exe("C:\\no\\such.exe", 24, &wic).is_none());
        assert!(load_parsing("C:\\no\\such.exe", true, 24, &wic).is_err());
    }

    #[test]
    fn fits_inside() {
        assert_eq!(fit(32, 32, 24), (24, 24));
        assert_eq!(fit(16, 16, 24), (16, 16));
        assert_eq!(fit(256, 128, 24), (24, 12));
        assert_eq!(fit(100, 300, 30), (10, 30));
    }
}
