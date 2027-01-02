//! System tray hosting.
//!
//! Apps add tray icons by sending WM_COPYDATA to the first top-level window of
//! class "Shell_TrayWnd". Beckon creates its own window of that class, kept
//! above Explorer's, so it receives those messages. Every message is also
//! forwarded to Explorer, so Explorer's own tray stays complete and nothing is
//! lost if Beckon stops. App-bar messages (SHAppBarMessage) arrive here too and
//! are passed straight through to Explorer.

use std::cell::RefCell;

use windows::core::{w, GUID};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util;

const SIGNATURE: i32 = 0x3475_3423;
const COPYDATA_APPBAR: usize = 0;
const COPYDATA_NOTIFY: usize = 1;
const COPYDATA_ICON_RECT: usize = 3;

const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x01;
const NIF_ICON: u32 = 0x02;
const NIF_TIP: u32 = 0x04;
const NIF_STATE: u32 = 0x08;
const NIF_INFO: u32 = 0x10;
const NIF_GUID: u32 = 0x20;
const NIS_HIDDEN: u32 = 0x01;
const NIN_SELECT: u32 = WM_USER;

const TIMER_RAISE: usize = 1;

/// Posted to Beckon's main window after a tray change; WPARAM holds the
/// `CHANGED_*` bits saying what has to be drawn again.
pub const WM_BECKON_TRAY_CHANGED: u32 = WM_APP + 10;
/// An icon the bars show changed (added, removed, new picture, shown/hidden).
pub const CHANGED_BAR: usize = 1;
/// An icon in the overflow flyout changed.
pub const CHANGED_FLYOUT: usize = 2;

/// NOTIFYICONDATAW as sent between processes: handles are always 32 bits.
#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyIconData32 {
    cb_size: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback: u32,
    icon: u32,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: GUID,
    balloon_icon: u32,
}

#[repr(C)]
struct ShellTrayData {
    signature: i32,
    message: u32,
    nid: NotifyIconData32,
}

#[repr(C)]
struct IconIdentifier {
    magic: i32,
    message: i32,
    cb_size: i32,
    padding: i32,
    hwnd: u32,
    uid: u32,
    guid: GUID,
}

#[derive(Debug, Clone)]
pub struct TrayIcon {
    /// Beckon's own id, stable while the icon exists.
    pub id: u64,
    pub hwnd: isize,
    pub uid: u32,
    pub guid: Option<GUID>,
    pub callback: u32,
    pub icon: isize,
    /// Bumped whenever the icon image changes (bitmap cache key).
    pub icon_rev: u64,
    /// Hash of the icon's pixels, so an app setting the same picture again
    /// (many do, every second) costs no repaint.
    icon_hash: u64,
    pub tip: String,
    pub version: u32,
    pub hidden: bool,
    pub exe: String,
    pub promoted: bool,
}

impl TrayIcon {
    pub fn cache_key(&self) -> u64 {
        // The low bits wrap after a million picture changes; ids never
        // share bits with them, so one icon's key can't become another's.
        // (A changed picture's old key is forgotten in `replace_icon`.)
        (self.id << 20) | (self.icon_rev & 0xF_FFFF)
    }

    pub fn hicon(&self) -> HICON {
        HICON(self.icon as *mut _)
    }
}

struct Tray {
    hwnd: HWND,
    notify: HWND,
    icons: Vec<TrayIcon>,
    next_id: u64,
    pinned: Vec<String>,
    /// Programs kept behind the ^ button even if Windows Settings promoted them.
    unpinned: Vec<String>,
    show_all: bool,
    /// Where each icon was last drawn (screen pixels), for Shell_NotifyIconGetRect.
    rects: Vec<(u64, RECT)>,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Tray) -> R) -> Option<R> {
    TRAY.with(|t| t.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn is_running() -> bool {
    TRAY.with(|t| t.try_borrow().map_or(true, |t| t.is_some()))
}

/// Icons to show in the bar (promoted) and in the overflow flyout.
pub fn icons() -> (Vec<TrayIcon>, Vec<TrayIcon>) {
    with(|t| {
        let visible: Vec<TrayIcon> = t
            .icons
            .iter()
            .filter(|i| !i.hidden && i.icon != 0)
            .cloned()
            .collect();
        let (mut shown, overflow): (Vec<_>, Vec<_>) =
            visible.into_iter().partition(|i| t.show_all || i.promoted);
        // Icons kept on the bar show in the order they were dragged into;
        // the rest (promoted in Windows Settings) follow in arrival order.
        shown.sort_by_key(|i| {
            t.pinned
                .iter()
                .position(|p| *p == i.exe) // both already lower case
                .unwrap_or(usize::MAX)
        });
        (shown, overflow)
    })
    .unwrap_or_default()
}

pub fn set_options(pinned: &[String], unpinned: &[String], show_all: bool) {
    with(|t| {
        t.pinned = pinned.iter().map(|p| p.to_lowercase()).collect();
        t.unpinned = unpinned.iter().map(|p| p.to_lowercase()).collect();
        t.show_all = show_all;
        let promoted = promoted_set();
        for i in t.icons.iter_mut() {
            i.promoted = is_promoted(&promoted, &t.pinned, &t.unpinned, &i.exe, i.uid);
        }
    });
}

/// Whether icons can be dragged between the bar and the ^ flyout: off with
/// "Show every icon" (no flyout) and for icons whose program is unknown.
pub fn can_move(id: u64) -> bool {
    with(|t| !t.show_all && t.icons.iter().any(|i| i.id == id && !i.exe.is_empty()))
        .unwrap_or(false)
}

/// Keeps an icon's program on the bar. `order` is the bar's icons, left to
/// right, as they should be after the drop (including `id`). Saved to config.toml.
pub fn keep_on_bar(id: u64, order: &[u64]) {
    let lists = with(|t| {
        let exe_of_id = |id: u64| {
            t.icons
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.exe.to_lowercase())
                .filter(|e| !e.is_empty())
        };
        let moved = exe_of_id(id)?;
        let mut pinned: Vec<String> = Vec::new();
        for e in order.iter().filter_map(|i| exe_of_id(*i)) {
            if !pinned.contains(&e) {
                pinned.push(e);
            }
        }
        if !pinned.contains(&moved) {
            pinned.push(moved.clone());
        }
        // Programs kept on the bar that aren't running keep their place at the end.
        for p in &t.pinned {
            if !pinned.contains(p) {
                pinned.push(p.clone());
            }
        }
        let unpinned: Vec<String> = t
            .unpinned
            .iter()
            .filter(|u| **u != moved)
            .cloned()
            .collect();
        tracing::info!(exe = %moved, "tray icon kept on the bar by dragging");
        Some((pinned, unpinned))
    })
    .flatten();
    if let Some((pinned, unpinned)) = lists {
        save(pinned, unpinned);
    }
}

/// Sends an icon's program back behind the ^ button. Saved to config.toml.
pub fn move_to_hidden(id: u64) {
    let lists = with(|t| {
        let moved = t
            .icons
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.exe.to_lowercase())
            .filter(|e| !e.is_empty())?;
        let pinned: Vec<String> = t.pinned.iter().filter(|p| **p != moved).cloned().collect();
        let mut unpinned = t.unpinned.clone();
        if !unpinned.contains(&moved) {
            unpinned.push(moved.clone());
        }
        tracing::info!(exe = %moved, "tray icon moved to hidden icons by dragging");
        Some((pinned, unpinned))
    })
    .flatten();
    if let Some((pinned, unpinned)) = lists {
        save(pinned, unpinned);
    }
}

/// Applies new lists right away (the bars redraw now) and writes them to
/// config.toml (the reload that follows finds nothing new to apply).
fn save(pinned: Vec<String>, unpinned: Vec<String>) {
    let show_all = with(|t| t.show_all).unwrap_or(false);
    set_options(&pinned, &unpinned, show_all);
    crate::settings::save_tray_lists(&pinned, &unpinned);
    crate::bar::repaint_all();
}

/// Records where an icon was drawn, in screen pixels.
pub fn set_rect(id: u64, r: RECT) {
    with(|t| {
        t.rects.retain(|(i, _)| *i != id);
        t.rects.push((id, r));
    });
}

/// Starts hosting the tray. Apps are asked to re-add their icons.
pub fn start(notify: HWND, pinned: &[String], unpinned: &[String], show_all: bool) {
    if TRAY.with(|t| t.borrow().is_some()) {
        raise();
        return;
    }
    let hwnd = match create_window() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("tray host failed: {e}");
            return;
        }
    };
    TRAY_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);
    TRAY.with(|t| {
        *t.borrow_mut() = Some(Tray {
            hwnd,
            notify,
            icons: Vec::new(),
            next_id: 1,
            pinned: Vec::new(),
            unpinned: Vec::new(),
            show_all,
            rects: Vec::new(),
        })
    });
    set_options(pinned, unpinned, show_all);
    raise();
    unsafe {
        // Explorer competes for the tray all the time; as the shell only a
        // stray Explorer started later could, so look less often.
        if crate::shell::active() {
            crate::util::set_lazy_timer(hwnd, TIMER_RAISE, 10_000);
        } else {
            let _ = SetTimer(Some(hwnd), TIMER_RAISE, 2000, None);
        }
    }
    tracing::info!("tray host started");
    crate::app::note_self_broadcast();
    crate::taskbar::broadcast_taskbar_created();
}

// ---------- Owner exit ----------
//
// An app that quits or crashes without removing its icons leaves them behind.
// Beckon used to notice by watching every window destroyed system-wide; now it
// waits on each icon owner's process instead.

/// Posted to the tray window when a watched icon owner's process ended (wparam = pid).
const WM_TRAY_OWNER_GONE: u32 = WM_APP + 72;
static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Watched processes: (pid, wait handle, process handle).
static OWNERS: std::sync::Mutex<Vec<(u32, isize, isize)>> = std::sync::Mutex::new(Vec::new());

unsafe extern "system" fn owner_exited(ctx: *mut core::ffi::c_void, _timed_out: u8) {
    let h = TRAY_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 {
        crate::util::post(
            crate::util::isize_to_hwnd(h),
            WM_TRAY_OWNER_GONE,
            ctx as usize,
            0,
        );
    }
}

/// Starts waiting for the process that owns `hwnd` to end (once per process).
fn watch_owner(hwnd: isize) {
    use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Threading::{
        OpenProcess, RegisterWaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE, WT_EXECUTEONLYONCE,
    };
    let pid = crate::util::pid_of(util::isize_to_hwnd(hwnd));
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let Ok(mut owners) = OWNERS.lock() else {
        return;
    };
    if owners.iter().any(|o| o.0 == pid) {
        return;
    }
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return;
        };
        let mut wait = HANDLE::default();
        if RegisterWaitForSingleObject(
            &mut wait,
            process,
            Some(owner_exited),
            Some(pid as usize as *const _),
            INFINITE,
            WT_EXECUTEONLYONCE,
        )
        .is_ok()
            && wait != INVALID_HANDLE_VALUE
        {
            owners.push((pid, wait.0 as isize, process.0 as isize));
        } else {
            let _ = windows::Win32::Foundation::CloseHandle(process);
        }
    }
}

/// Stops waiting for `pid` (or for every process when None).
fn unwatch(pid: Option<u32>) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::UnregisterWait;
    let gone: Vec<(u32, isize, isize)> = match OWNERS.lock() {
        Ok(mut o) => {
            let (gone, keep) = o.drain(..).partition(|x| pid.is_none_or(|p| x.0 == p));
            *o = keep;
            gone
        }
        Err(_) => return,
    };
    for (_, wait, process) in gone {
        unsafe {
            let _ = UnregisterWait(HANDLE(wait as *mut _));
            let _ = CloseHandle(HANDLE(process as *mut _));
        }
    }
}

/// Stops hosting. Explorer already has every icon, because all messages were forwarded.
pub fn stop() {
    unwatch(None);
    TRAY_HWND.store(0, std::sync::atomic::Ordering::Relaxed);
    let tray = TRAY.with(|t| t.borrow_mut().take());
    if let Some(t) = tray {
        for i in &t.icons {
            drop_icon(i);
        }
        unsafe {
            let _ = DestroyWindow(t.hwnd);
        }
        tracing::info!("tray host stopped");
    }
}

fn restack(hwnd: HWND, after: HWND) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let _ = unsafe { SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, flags) };
}

/// Sends an app-bar message straight to Explorer. Beckon's own bars and taskbar
/// settings bypass the tray host: our window is moved behind Explorer's for the
/// call, so SHAppBarMessage finds Explorer's tray, then it comes back in front.
pub fn appbar(msg: u32, data: &mut windows::Win32::UI::Shell::APPBARDATA) -> usize {
    if crate::shell::active() {
        // No Explorer: Beckon answers its own bars.
        return crate::appbars::handle(msg, data);
    }
    let ours = TRAY.with(|t| t.try_borrow().ok().and_then(|t| t.as_ref().map(|t| t.hwnd)));
    if let Some(h) = ours {
        restack(h, HWND_BOTTOM);
    }
    let r = unsafe { windows::Win32::UI::Shell::SHAppBarMessage(msg, data) };
    if ours.is_some() {
        raise();
    }
    r
}

/// Keeps our window ahead of Explorer's, so apps find ours first.
pub fn raise() {
    if let Some(h) = with(|t| t.hwnd) {
        restack(h, HWND_TOPMOST);
    }
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("Shell_TrayWnd");
        util::register_class("Shell_TrayWnd", Some(wndproc), Default::default())?;
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            None,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Apps running elevated must still reach us.
        for m in [WM_COPYDATA, WM_DISPLAYCHANGE] {
            let _ = ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, None);
        }
        Ok(hwnd)
    }
}

/// Explorer's tray window, which gets a copy of every message.
fn explorer() -> Option<HWND> {
    crate::taskbar::primary()
}

fn forward(wparam: WPARAM, lparam: LPARAM) -> Option<isize> {
    // explorer() never returns our own window, so this cannot loop. Forwards may
    // nest: Explorer notifies our bars while handling an app-bar call, and they
    // answer with app-bar calls of their own, which come back through here.
    let target = explorer()?;
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            target,
            WM_COPYDATA,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            3000,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result as isize)
}

fn wide_str(buf: &[u16]) -> String {
    crate::util::from_wide(buf)
}

fn same_icon(i: &TrayIcon, nid: &NotifyIconData32) -> bool {
    if nid.flags & NIF_GUID != 0 && nid.guid != GUID::zeroed() {
        return i.guid == Some(nid.guid);
    }
    i.hwnd == nid.hwnd as i32 as isize && i.uid == nid.uid
}

fn copy_icon(h: u32) -> isize {
    if h == 0 {
        return 0;
    }
    unsafe { CopyIcon(HICON(h as i32 as isize as *mut _)).map_or(0, |c| c.0 as isize) }
}

fn exe_of(hwnd: isize) -> String {
    crate::icons::exe_path(util::isize_to_hwnd(hwnd))
        .and_then(|p| p.rsplit('\\').next().map(|s| s.to_lowercase()))
        .unwrap_or_default()
}

/// (exe file name, UID) pairs, see `promoted_set`.
type Promoted = Vec<(String, Option<u32>)>;

/// `promoted_set`, read at most once in two seconds: at sign-in dozens of
/// icons arrive in a burst, and each read walks a whole registry key.
fn promoted_recent() -> Promoted {
    thread_local! {
        static RECENT: std::cell::RefCell<Option<(std::time::Instant, Promoted)>> =
            const { std::cell::RefCell::new(None) };
    }
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        match r.as_ref() {
            Some((at, set)) if at.elapsed() < std::time::Duration::from_secs(2) => set.clone(),
            _ => {
                let set = promoted_set();
                *r = Some((std::time::Instant::now(), set.clone()));
                set
            }
        }
    })
}

/// (exe file name, UID) pairs the user promoted to the taskbar in Windows settings.
fn promoted_set() -> Vec<(String, Option<u32>)> {
    let mut out = Vec::new();
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\NotifyIconSettings"),
            Some(0),
            KEY_READ,
            &mut root,
        )
        .is_err()
        {
            return out;
        }
        let mut index = 0u32;
        loop {
            let mut name = [0u16; 64];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                root,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            index += 1;
            let sub = util::wide(&String::from_utf16_lossy(&name[..len as usize]));
            let read_dword = |value: windows::core::PCWSTR| util::reg_dword(root, &sub, value);
            if read_dword(w!("IsPromoted")) != Some(1) {
                continue;
            }
            let Some(path) = util::reg_string(root, &sub, w!("ExecutablePath")) else {
                continue;
            };
            let file = path.rsplit('\\').next().unwrap_or("").to_lowercase();
            out.push((file, read_dword(w!("UID"))));
        }
        let _ = RegCloseKey(root);
    }
    out
}

fn is_promoted(
    promoted: &[(String, Option<u32>)],
    pinned: &[String],
    unpinned: &[String],
    exe: &str,
    uid: u32,
) -> bool {
    if exe.is_empty() || unpinned.iter().any(|p| p == exe) {
        return false;
    }
    pinned.iter().any(|p| p == exe)
        || promoted
            .iter()
            .any(|(file, u)| file == exe && u.is_none_or(|u| u == uid))
}

/// Where an icon is drawn: 0 nowhere, CHANGED_BAR on the bars, CHANGED_FLYOUT
/// in the overflow flyout (the same split as `icons`).
fn place_of(show_all: bool, i: &TrayIcon) -> usize {
    if i.hidden || i.icon == 0 {
        0
    } else if show_all || i.promoted {
        CHANGED_BAR
    } else {
        CHANGED_FLYOUT
    }
}

/// Most tray icons kept at once (Explorer has no visible limit, but no PC needs
/// anywhere near this many).
const MAX_ICONS: usize = 512;

/// Applies one Shell_NotifyIcon call. Returns the result the app sees and the
/// `CHANGED_*` bits for what must be drawn again (0 for a tooltip-only change
/// or a picture identical to the old one).
fn apply(t: &mut Tray, message: u32, nid: &NotifyIconData32) -> (bool, usize) {
    let pos = t.icons.iter().position(|i| same_icon(i, nid));
    let before = pos.map_or(0, |p| place_of(t.show_all, &t.icons[p]));
    let id = pos.map(|p| t.icons[p].id);
    let mut picture = false;
    let ok = apply_inner(t, message, nid, pos, &mut picture);
    let after = match id {
        Some(id) => t
            .icons
            .iter()
            .find(|i| i.id == id)
            .map_or(0, |i| place_of(t.show_all, i)),
        // Added: the new icon is last.
        None if ok && message == NIM_ADD => t.icons.last().map_or(0, |i| place_of(t.show_all, i)),
        None => 0,
    };
    let changed = if before != after {
        before | after
    } else if picture {
        after
    } else {
        0
    };
    (ok, changed)
}

fn apply_inner(
    t: &mut Tray,
    message: u32,
    nid: &NotifyIconData32,
    pos: Option<usize>,
    picture: &mut bool,
) -> bool {
    match message {
        NIM_ADD => {
            if pos.is_some() {
                return false;
            }
            if t.icons.len() >= MAX_ICONS {
                // Any process may send these (sandboxed ones too): don't let
                // one grow the tray without bound.
                tracing::warn!(count = t.icons.len(), "tray full; icon refused");
                return false;
            }
            let hwnd = nid.hwnd as i32 as isize;
            let exe = exe_of(hwnd);
            let promoted = is_promoted(&promoted_recent(), &t.pinned, &t.unpinned, &exe, nid.uid);
            let id = t.next_id;
            t.next_id += 1;
            let mut icon = TrayIcon {
                id,
                hwnd,
                uid: nid.uid,
                guid: (nid.flags & NIF_GUID != 0).then_some(nid.guid),
                callback: 0,
                icon: 0,
                icon_rev: 0,
                icon_hash: 0,
                tip: String::new(),
                version: 0,
                hidden: false,
                exe,
                promoted,
            };
            *picture = update(&mut icon, nid);
            t.icons.push(icon);
            watch_owner(hwnd);
            true
        }
        NIM_MODIFY => match pos {
            Some(p) => {
                *picture = update(&mut t.icons[p], nid);
                true
            }
            None => false,
        },
        NIM_DELETE => match pos {
            Some(p) => {
                let i = t.icons.remove(p);
                t.rects.retain(|(id, _)| *id != i.id);
                drop_icon(&i);
                true
            }
            None => false,
        },
        NIM_SETVERSION => match pos {
            Some(p) => {
                t.icons[p].version = nid.version;
                true
            }
            None => false,
        },
        _ => true, // NIM_SETFOCUS and anything newer
    }
}

/// Applies NIM_ADD/NIM_MODIFY fields. Returns true if the picture changed.
fn update(i: &mut TrayIcon, nid: &NotifyIconData32) -> bool {
    let mut picture = false;
    if nid.flags & NIF_MESSAGE != 0 {
        i.callback = nid.callback;
    }
    if nid.flags & NIF_ICON != 0 {
        let new = copy_icon(nid.icon);
        let hash = icon_hash(new);
        if new != 0 && i.icon != 0 && hash != 0 && hash == i.icon_hash {
            // The same picture again: keep the old copy (and its cached bitmap).
            unsafe {
                let _ = DestroyIcon(HICON(new as *mut _));
            }
        } else {
            picture = true;
            i.icon_hash = hash;
            replace_icon(i, new);
        }
    }
    if nid.flags & NIF_TIP != 0 {
        i.tip = wide_str(&nid.tip);
    }
    if nid.flags & NIF_STATE != 0 && nid.state_mask & NIS_HIDDEN != 0 {
        i.hidden = nid.state & NIS_HIDDEN != 0;
    }
    picture
}

/// FNV-1a over the icon's mask and color bitmaps; 0 if they can't be read.
fn icon_hash(h: isize) -> u64 {
    use windows::Win32::Graphics::Gdi::{DeleteObject, GetBitmapBits, GetObjectW, BITMAP};
    if h == 0 {
        return 0;
    }
    let mut info = ICONINFO::default();
    if unsafe { GetIconInfo(HICON(h as *mut _), &mut info) }.is_err() {
        return 0;
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut ok = true;
    for bmp in [info.hbmMask, info.hbmColor] {
        if bmp.is_invalid() {
            continue;
        }
        let mut b = BITMAP::default();
        let n = unsafe {
            GetObjectW(
                bmp.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut b as *mut _ as *mut _),
            )
        };
        let len = (b.bmWidthBytes as usize) * (b.bmHeight.unsigned_abs() as usize);
        if n == 0 || len == 0 || len > 4 << 20 {
            ok = false;
        } else {
            let mut buf = vec![0u8; len];
            let got = unsafe { GetBitmapBits(bmp, len as i32, buf.as_mut_ptr() as *mut _) };
            if got <= 0 {
                ok = false;
            }
            for &x in &buf[..got.max(0) as usize] {
                hash ^= x as u64;
                hash = hash.wrapping_mul(0x100000001b3);
            }
            hash ^= ((b.bmWidth as u64) << 32) | b.bmHeight as u32 as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        unsafe {
            let _ = DeleteObject(bmp.into());
        }
    }
    if ok && hash != 0 {
        hash
    } else {
        0
    }
}

/// Lets go of an icon's picture.
fn drop_icon(i: &TrayIcon) {
    crate::icons::forget_key(i.cache_key());
    if i.icon != 0 {
        let _ = unsafe { DestroyIcon(HICON(i.icon as *mut _)) };
    }
}

fn replace_icon(i: &mut TrayIcon, new: isize) {
    drop_icon(i);
    i.icon = new;
    i.icon_rev += 1;
}

fn icon_rect(id: &IconIdentifier) -> Option<RECT> {
    with(|t| {
        let icon = t.icons.iter().find(|i| {
            if id.guid != GUID::zeroed() {
                i.guid == Some(id.guid)
            } else {
                i.hwnd == id.hwnd as i32 as isize && i.uid == id.uid
            }
        })?;
        t.rects.iter().find(|(k, _)| *k == icon.id).map(|(_, r)| *r)
    })
    .flatten()
}

/// What an app sent about its icon. Any process can send anything: what is
/// missing at the end stays zero, and without the signature it is no message.
fn read_notify(bytes: &[u8]) -> Option<ShellTrayData> {
    let mut data: ShellTrayData = unsafe { std::mem::zeroed() };
    let n = bytes.len().min(std::mem::size_of::<ShellTrayData>());
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), &mut data as *mut _ as *mut u8, n);
    }
    (data.signature == SIGNATURE).then_some(data)
}

fn on_copydata(wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _probe = crate::stats::probe("tray messages");
    if lparam.0 == 0 {
        return LRESULT(0);
    }
    let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    match cds.dwData {
        COPYDATA_NOTIFY if cds.cbData >= 32 && !cds.lpData.is_null() => {
            // Explorer gets the same call first-hand, so its tray stays complete.
            let _ = forward(wparam, lparam);
            let bytes =
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
            let Some(data) = read_notify(bytes) else {
                return LRESULT(0);
            };
            let ((ok, changed), notify) = with(|t| (apply(t, data.message, &data.nid), t.notify))
                .unwrap_or(((false, 0), HWND::default()));
            // A balloon tip ("Backup finished", "Device ready"). Explorer
            // draws these; as the shell Beckon has to, or they are lost.
            if ok && matches!(data.message, NIM_ADD | NIM_MODIFY) && data.nid.flags & NIF_INFO != 0
            {
                let body = wide_str(&data.nid.info);
                if !body.trim().is_empty() {
                    let from = with(|t| {
                        t.icons
                            .iter()
                            .find(|i| same_icon(i, &data.nid))
                            .map(|i| (i.tip.clone(), i.exe.clone()))
                    })
                    .flatten()
                    .unwrap_or_default();
                    let name = match from.0.lines().next().map(str::trim) {
                        Some(tip) if !tip.is_empty() => tip.to_string(),
                        _ => from.1.trim_end_matches(".exe").to_string(),
                    };
                    crate::toasts::balloon(&name, &wide_str(&data.nid.info_title), &body);
                }
            }
            if changed != 0 {
                crate::util::post(notify, WM_BECKON_TRAY_CHANGED, changed, 0);
            }
            LRESULT(ok as isize)
        }
        COPYDATA_ICON_RECT
            if cds.cbData as usize >= std::mem::size_of::<IconIdentifier>()
                && !cds.lpData.is_null() =>
        {
            let id = &unsafe { std::ptr::read_unaligned(cds.lpData as *const IconIdentifier) };
            if id.magic != SIGNATURE {
                return LRESULT(0);
            }
            match icon_rect(id) {
                Some(r) => {
                    let pack =
                        |a: i32, b: i32| ((a as u16 as u32) | ((b as u16 as u32) << 16)) as isize;
                    LRESULT(if id.message == 1 {
                        pack(r.left, r.top)
                    } else {
                        pack(r.right, r.bottom)
                    })
                }
                // Not drawn right now (overflow closed): let Explorer answer.
                None => LRESULT(forward(wparam, lparam).unwrap_or(0)),
            }
        }
        COPYDATA_APPBAR => match forward(wparam, lparam) {
            Some(r) => LRESULT(r),
            // No Explorer (Beckon is the shell): answer here.
            None if crate::shell::active() => LRESULT(crate::appbars::on_copydata(cds)),
            None => LRESULT(0),
        },
        _ => LRESULT(forward(wparam, lparam).unwrap_or(0)),
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => on_copydata(wparam, lparam),
        WM_TRAY_OWNER_GONE => {
            unwatch(Some(wparam.0 as u32));
            if prune() {
                if let Some(notify) = with(|t| t.notify) {
                    crate::util::post(
                        notify,
                        WM_BECKON_TRAY_CHANGED,
                        CHANGED_BAR | CHANGED_FLYOUT,
                        0,
                    );
                }
            }
            LRESULT(0)
        }
        // Shell components (Win+N, the notification center and others) talk to
        // "the" taskbar window with private messages; pass them to Explorer's.
        m if m >= WM_USER || m == WM_COMMAND || m == WM_HOTKEY => match explorer() {
            Some(target) => {
                let mut result = 0usize;
                let _ = SendMessageTimeoutW(
                    target,
                    m,
                    wparam,
                    lparam,
                    SMTO_ABORTIFHUNG | SMTO_NORMAL,
                    2000,
                    Some(&mut result),
                );
                LRESULT(result as isize)
            }
            None => DefWindowProcW(hwnd, msg, wparam, lparam),
        },
        WM_TIMER if wparam.0 == TIMER_RAISE => {
            // Explorer may have put its own tray window back in front.
            let first = FindWindowW(w!("Shell_TrayWnd"), None).unwrap_or_default();
            if first != hwnd {
                tracing::info!("tray host moved back in front of Explorer's");
                raise();
                // Icons added meanwhile went only to Explorer: ask apps to re-add them.
                crate::app::note_self_broadcast();
                crate::taskbar::broadcast_taskbar_created();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------- Clicks ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    Left,
    Right,
    Double,
    Hover,
}

/// Sends a click to the app that owns icon `id`. `anchor` is the icon's center on screen.
pub fn click(id: u64, kind: Click, anchor: POINT) {
    let Some(icon) = with(|t| t.icons.iter().find(|i| i.id == id).cloned()).flatten() else {
        return;
    };
    let hwnd = util::isize_to_hwnd(icon.hwnd);
    if icon.callback == 0 || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return;
    }
    let pid = crate::util::pid_of(hwnd);
    unsafe {
        if kind != Click::Hover {
            let _ = AllowSetForegroundWindow(pid);
            crate::startwin::user_opened(&icon.exe);
        }
    }
    let v4 = icon.version >= 4;
    // NOTIFYICON_VERSION: these get the "selected" and "menu" messages too,
    // with the older layout. Some apps listen to nothing else.
    let v3 = icon.version >= 3;
    let send = |m: u32| {
        let (wp, lp) = if v4 {
            (
                ((anchor.x as u16 as u32) | ((anchor.y as u16 as u32) << 16)) as usize,
                ((m as u16 as u32) | ((icon.uid as u16 as u32) << 16)) as isize,
            )
        } else {
            (icon.uid as usize, m as isize)
        };
        unsafe {
            let _ = SendNotifyMessageW(hwnd, icon.callback, WPARAM(wp), LPARAM(lp));
        }
    };
    match kind {
        Click::Left => {
            send(WM_LBUTTONDOWN);
            send(WM_LBUTTONUP);
            if v3 {
                send(NIN_SELECT);
            }
        }
        Click::Right => {
            send(WM_RBUTTONDOWN);
            send(WM_RBUTTONUP);
            if v3 {
                send(WM_CONTEXTMENU);
            }
        }
        Click::Double => send(WM_LBUTTONDBLCLK),
        Click::Hover => send(WM_MOUSEMOVE),
    }
}

pub fn tip(id: u64) -> Option<String> {
    with(|t| t.icons.iter().find(|i| i.id == id).map(|i| i.tip.clone()))
        .flatten()
        .filter(|s| !s.is_empty())
}

/// Removes icons whose owner window is gone (apps that crash never remove theirs).
/// True if `hwnd` owns a tray icon (its closing must prune the tray).
pub fn owns(hwnd: isize) -> bool {
    with(|t| t.icons.iter().any(|i| i.hwnd == hwnd)).unwrap_or(false)
}

pub fn prune() -> bool {
    with(|t| {
        let before = t.icons.len();
        t.icons.retain(|i| {
            let alive = unsafe { IsWindow(Some(util::isize_to_hwnd(i.hwnd))).as_bool() };
            if !alive {
                drop_icon(i);
            }
            alive
        });
        before != t.icons.len()
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(message: u32, uid: u32, flags: u32) -> Vec<u8> {
        let mut b = Vec::new();
        // No window: these must work for an app that is gone, too.
        for v in [SIGNATURE as u32, message, 956, 0, uid, flags, 0x401, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    fn tray() -> Tray {
        Tray {
            hwnd: HWND::default(),
            notify: HWND::default(),
            icons: Vec::new(),
            next_id: 1,
            pinned: Vec::new(),
            unpinned: Vec::new(),
            show_all: true,
            rects: Vec::new(),
        }
    }

    #[test]
    fn short_and_foreign_messages_are_no_icons() {
        assert!(read_notify(&[]).is_none());
        assert!(read_notify(&[0xff; 2000]).is_none());
        let whole = message(NIM_ADD, 7, NIF_TIP);
        assert!(read_notify(&whole[..3]).is_none());
        // Cut off anywhere after the signature, the rest counts as zero.
        for n in 4..whole.len() {
            assert!(read_notify(&whole[..n]).is_some());
        }
        let data = read_notify(&whole).unwrap();
        assert_eq!((data.message, data.nid.uid), (NIM_ADD, 7));
        assert_eq!(wide_str(&data.nid.tip), "");
    }

    #[test]
    fn a_tip_without_an_end_is_read_to_its_end() {
        let mut b = message(NIM_ADD, 7, NIF_TIP);
        b.resize(std::mem::size_of::<ShellTrayData>() + 100, b'A');
        let mut t = tray();
        let data = read_notify(&b).unwrap();
        assert!(apply(&mut t, data.message, &data.nid).0);
        assert_eq!(t.icons[0].tip, "\u{4141}".repeat(128));
    }

    #[test]
    fn odd_messages_leave_the_tray_in_order() {
        let mut t = tray();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let mut b = message((random() % 6) as u32, (random() % 300) as u32, 0);
            // Any flags, and garbage in every field after them.
            b.truncate(20);
            b.extend((0..random() % 1000).map(|_| (random() >> 32) as u8));
            let data = read_notify(&b).unwrap();
            apply(&mut t, data.message, &data.nid);
            assert!(t.icons.len() <= MAX_ICONS);
        }
        // No id twice, and what can be added can be removed.
        let mut ids: Vec<u64> = t.icons.iter().map(|i| i.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), t.icons.len());
        for i in &t.icons {
            drop_icon(i);
        }
        t.icons.clear();
        let add = read_notify(&message(NIM_ADD, 5, 0)).unwrap();
        assert!(apply(&mut t, NIM_ADD, &add.nid).0);
        assert!(!apply(&mut t, NIM_ADD, &add.nid).0, "added twice");
        assert!(apply(&mut t, NIM_DELETE, &add.nid).0);
        assert!(!apply(&mut t, NIM_DELETE, &add.nid).0, "removed twice");
        assert!(t.icons.is_empty());
    }
}
