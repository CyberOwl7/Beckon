//! Clipboard history (this session only, in memory) and pinned snippets
//! (saved in `%APPDATA%\Beckon\snippets.toml`).
//!
//! Beckon listens for clipboard changes and keeps the last 50 text or image
//! copies. Copies that an app marks as private are skipped: password managers
//! set "ExcludeClipboardContentFromMonitorProcessing" or
//! "CanIncludeInClipboardHistory" = 0, the same signals Windows' own history
//! honours. Nothing from the history is written to disk.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};
use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL,
};

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const MAX: usize = 50;
/// Images bigger than this aren't kept (a full-screen 4K capture is ~33 MB).
const MAX_IMAGE: usize = 48 * 1024 * 1024;
/// All kept images together stay under this; the oldest go first. Images
/// are kept uncompressed in Beckon's own memory until it exits, so this is
/// what a run of screenshots can add to it (it was 200 MB).
const MAX_IMAGE_TOTAL: usize = 64 * 1024 * 1024;
/// At most this many images are kept, the newest ones.
const MAX_IMAGES: usize = 3;

#[derive(Clone, PartialEq)]
pub enum Clip {
    Text(String),
    /// A device-independent bitmap (CF_DIB), with its size for the label.
    Image {
        /// Shared, so copying the history (menu rows, paints) stays cheap.
        dib: std::rc::Rc<Vec<u8>>,
        w: i32,
        h: i32,
    },
}

impl Clip {
    /// One line for the menu.
    pub fn label(&self) -> String {
        match self {
            Clip::Text(t) => {
                let one: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
                let mut s: String = one.chars().take(90).collect();
                if one.chars().count() > 90 {
                    s.push('…');
                }
                s
            }
            Clip::Image { w, h, .. } => format!("Image, {w} × {h}"),
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Clip::Text(t) => Some(t),
            Clip::Image { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snippet {
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SnippetFile {
    snippets: Vec<Snippet>,
}

thread_local! {
    static HISTORY: RefCell<Vec<Clip>> = const { RefCell::new(Vec::new()) };
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn snippets_path() -> std::path::PathBuf {
    crate::paths::config_dir().join("snippets.toml")
}

pub fn snippets() -> Vec<Snippet> {
    std::fs::read_to_string(snippets_path())
        .ok()
        .and_then(|t| toml::from_str::<SnippetFile>(&t).ok())
        .map(|f| f.snippets)
        .unwrap_or_default()
}

fn save_snippets(list: Vec<Snippet>) {
    let text = toml::to_string_pretty(&SnippetFile { snippets: list }).unwrap_or_default();
    let body = format!(
        "# Beckon snippets: pinned clipboard texts, listed first in clipboard history.\n\n{text}"
    );
    // A file with a typo (or in another encoding) reads as no snippets: don't
    // overwrite it with that.
    if !crate::util::may_rewrite::<SnippetFile>(&snippets_path()) {
        return;
    }
    if let Err(e) = crate::util::write_atomic(&snippets_path(), body) {
        tracing::error!("snippets not saved: {e}");
    }
}

/// Pins a text as a snippet (no duplicates).
pub fn pin_snippet(text: &str) {
    let mut list = snippets();
    if !list.iter().any(|s| s.text == text) {
        list.insert(
            0,
            Snippet {
                text: text.to_string(),
            },
        );
        save_snippets(list);
    }
}

pub fn unpin_snippet(i: usize) {
    let mut list = snippets();
    if i < list.len() {
        list.remove(i);
        save_snippets(list);
    }
}

/// The history, newest first.
pub fn history() -> Vec<Clip> {
    HISTORY.with(|h| h.borrow().clone())
}

/// Whether history entry `i` is an image (without copying the history).
pub fn is_image(i: usize) -> bool {
    HISTORY.with(|h| matches!(h.borrow().get(i), Some(Clip::Image { .. })))
}

/// Removes the entry equal to `c`, wherever it is now.
pub fn remove_clip(c: &Clip) {
    HISTORY.with(|h| h.borrow_mut().retain(|x| x != c));
}

pub fn clear() {
    HISTORY.with(|h| h.borrow_mut().clear());
}

/// Starts listening for clipboard changes on `hwnd` (it gets WM_CLIPBOARDUPDATE).
pub fn listen(hwnd: HWND) {
    if let Err(e) = unsafe { AddClipboardFormatListener(hwnd) } {
        tracing::warn!("clipboard history unavailable: {e}");
    }
}

/// History on or off (off also forgets what was kept).
pub fn set_enabled(on: bool) {
    ENABLED.with(|c| c.set(on));
    if !on {
        clear();
    }
}

pub fn enabled() -> bool {
    ENABLED.with(|c| c.get())
}

fn format(name: windows::core::PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

/// Reads a whole global memory block.
unsafe fn global_bytes(h: HANDLE) -> Option<Vec<u8>> {
    let g = HGLOBAL(h.0);
    let size = GlobalSize(g);
    if size == 0 || size > MAX_IMAGE {
        return None;
    }
    let p = GlobalLock(g) as *const u8;
    if p.is_null() {
        return None;
    }
    let v = std::slice::from_raw_parts(p, size).to_vec();
    let _ = GlobalUnlock(g);
    Some(v)
}

/// Opens the clipboard, retrying briefly while another app holds it.
/// `owner` None opens it for reading only (no window is needed for that).
fn open(owner: Option<HWND>) -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(owner) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    false
}

/// Posted to the main window when the reader thread has a new copy
/// (`take_read`).
pub const WM_BECKON_CLIP_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 74;

/// A copy as the reader thread hands it over (a `Clip` is tied to the UI
/// thread by its shared image buffer).
enum Raw {
    Text(String),
    Image { dib: Vec<u8>, w: i32, h: i32 },
}

/// Copies read and not yet taken by the UI thread.
static READ: std::sync::Mutex<Vec<Raw>> = std::sync::Mutex::new(Vec::new());
/// Wakes the reader thread; carries the window to tell. None inside: the
/// thread could not be started.
static READER: std::sync::OnceLock<Option<std::sync::mpsc::Sender<isize>>> =
    std::sync::OnceLock::new();

/// WM_CLIPBOARDUPDATE: has the new copy read on the reader thread. Reading
/// can take long (the clipboard may be held by another app, an app that
/// renders its copy on demand may be slow or hung, a screenshot is tens of
/// megabytes), and this thread also runs the mouse and keyboard hooks.
pub fn on_update(owner: HWND) {
    if !ENABLED.with(|c| c.get()) {
        return;
    }
    let reader = READER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<isize>();
        std::thread::Builder::new()
            .name("beckon-clipboard".into())
            .spawn(move || read_loop(rx))
            .map_err(|e| tracing::warn!("clipboard reader thread not started: {e}"))
            .ok()
            .map(|_| tx)
    });
    let queued = reader
        .as_ref()
        .is_some_and(|tx| tx.send(owner.0 as isize).is_ok());
    if !queued {
        // No reader thread: here, as before.
        if let Some(raw) = read() {
            keep(raw);
            crate::menu::history_changed();
        }
    }
}

fn read_loop(rx: std::sync::mpsc::Receiver<isize>) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    while let Ok(mut main) = rx.recv() {
        // Several changes in a row: what is on the clipboard now is read once.
        while let Ok(newer) = rx.try_recv() {
            main = newer;
        }
        let Some(raw) = read() else { continue };
        {
            let mut waiting = READ.lock().unwrap_or_else(|e| e.into_inner());
            // The UI thread is not taking them (it is stalled): don't pile
            // up screenshots meanwhile.
            if waiting.len() >= 4 {
                waiting.remove(0);
            }
            waiting.push(raw);
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(main as *mut _)),
                WM_BECKON_CLIP_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// WM_BECKON_CLIP_READY: puts what the reader thread read into the history.
pub fn take_read() {
    let read = std::mem::take(&mut *READ.lock().unwrap_or_else(|e| e.into_inner()));
    // Turned off since the copy was made: it is dropped.
    if read.is_empty() || !ENABLED.with(|c| c.get()) {
        return;
    }
    for raw in read {
        keep(raw);
    }
    // Rows of an open clipboard menu point into the history by index.
    crate::menu::history_changed();
}

fn keep(raw: Raw) {
    remember(match raw {
        Raw::Text(t) => Clip::Text(t),
        Raw::Image { dib, w, h } => Clip::Image {
            dib: std::rc::Rc::new(dib),
            w,
            h,
        },
    });
}

/// Reads the copy that is on the clipboard now, unless it is marked private
/// or is neither text nor an image.
fn read() -> Option<Raw> {
    let exclude = format(w!("ExcludeClipboardContentFromMonitorProcessing"));
    let can_include = format(w!("CanIncludeInClipboardHistory"));
    let viewer_ignore = format(w!("Clipboard Viewer Ignore"));
    unsafe {
        if !open(None) {
            return None;
        }
        // Checked with the clipboard open, so a private copy written while
        // `open` was retrying is still seen as private.
        let mut clip = None;
        let private = IsClipboardFormatAvailable(exclude).is_ok()
            || IsClipboardFormatAvailable(viewer_ignore).is_ok()
            || (IsClipboardFormatAvailable(can_include).is_ok()
                && GetClipboardData(can_include)
                    .ok()
                    .and_then(|h| global_bytes(h))
                    .is_some_and(|b| {
                        b.len() >= 4 && u32::from_le_bytes([b[0], b[1], b[2], b[3]]) == 0
                    }));
        if !private {
            if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
                if let Some(b) = global_bytes(h) {
                    let wide: Vec<u16> = b
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .take_while(|c| *c != 0)
                        .collect();
                    let t = String::from_utf16_lossy(&wide);
                    if !t.trim().is_empty() {
                        clip = Some(Raw::Text(t));
                    }
                }
            } else if let Ok(h) = GetClipboardData(CF_DIB) {
                if let Some(b) = global_bytes(h) {
                    if b.len() >= 12 {
                        let w = i32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                        let h = i32::from_le_bytes([b[8], b[9], b[10], b[11]]).abs();
                        clip = Some(Raw::Image { dib: b, w, h });
                    }
                }
            }
        }
        let _ = CloseClipboard();
        clip
    }
}

/// Puts `c` first in the history (moving it if it is already there) and keeps
/// the history within its count and image-size limits.
fn remember(c: Clip) {
    HISTORY.with(|h| {
        let mut h = h.borrow_mut();
        h.retain(|x| *x != c);
        h.insert(0, c);
        h.truncate(MAX);
        let (mut total, mut images) = (0usize, 0usize);
        h.retain(|x| match x {
            Clip::Image { dib, .. } => {
                total += dib.len();
                images += 1;
                total <= MAX_IMAGE_TOTAL && images <= MAX_IMAGES
            }
            Clip::Text(_) => true,
        });
    });
}

/// Puts a clip back on the clipboard.
pub fn set(owner: HWND, clip: &Clip) -> bool {
    let (fmt, bytes): (u32, Vec<u8>) = match clip {
        Clip::Text(t) => {
            let mut v: Vec<u8> = t.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            v.extend_from_slice(&[0, 0]);
            (CF_UNICODETEXT, v)
        }
        Clip::Image { dib, .. } => (CF_DIB, dib.as_ref().clone()),
    };
    if !open(Some(owner)) {
        return false;
    }
    unsafe {
        let _ = EmptyClipboard();
        let ok = match GlobalAlloc(GMEM_MOVEABLE, bytes.len()) {
            Ok(g) => {
                let p = GlobalLock(g) as *mut u8;
                if p.is_null() {
                    let _ = GlobalFree(Some(g));
                    false
                } else {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                    let _ = GlobalUnlock(g);
                    if SetClipboardData(fmt, Some(HANDLE(g.0))).is_ok() {
                        true
                    } else {
                        let _ = GlobalFree(Some(g));
                        false
                    }
                }
            }
            Err(_) => false,
        };
        let _ = CloseClipboard();
        // Move it to the front now, so menu rows built right after this match the
        // history (the clipboard-update message comes later).
        if ok && enabled() {
            remember(clip.clone());
        }
        ok
    }
}

/// Puts `clip` on the clipboard, brings back `target` and presses Ctrl+V there.
pub fn paste(owner: HWND, clip: &Clip, target: HWND) {
    if !set(owner, clip) {
        return;
    }
    if !target.is_invalid() {
        crate::winlist::activate(target);
    }
    let _ = std::thread::Builder::new()
        .name("beckon-paste".into())
        .spawn(|| {
            // Let the target window take focus first.
            std::thread::sleep(std::time::Duration::from_millis(80));
            let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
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
            let v = VIRTUAL_KEY(b'V' as u16);
            let inputs = [
                key(VK_CONTROL, false),
                key(v, false),
                key(v, true),
                key(VK_CONTROL, true),
            ];
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        });
}
