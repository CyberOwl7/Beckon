//! AIMP's own player row. AIMP doesn't tell Windows what it plays, so Beckon
//! asks it through its remote interface: a hidden window that takes commands
//! and tells listeners about changes, and shared memory with the current track.
//!
//! A thread with a message window does the talking (so a hung AIMP never holds
//! up Beckon) and hands what it learns to the media worker. It sleeps while
//! there is nothing to hear.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::media::Cmd;

/// Both AIMP's window class and the name of its shared memory.
const REMOTE: PCWSTR = w!("AIMP2_RemoteInfo");
const MAP_SIZE: usize = 2048;

// AIMP's remote interface (apiRemote.h in its SDK).
const WM_AIMP_COMMAND: u32 = WM_USER + 0x75;
const WM_AIMP_NOTIFY: u32 = WM_USER + 0x76;
const WM_AIMP_PROPERTY: u32 = WM_USER + 0x77;
const ALBUMART_ID: usize = 0x4149_5043;
const CMD_REGISTER_NOTIFY: usize = 11;
const CMD_PLAYPAUSE: usize = 14;
const CMD_NEXT: usize = 17;
const CMD_PREV: usize = 18;
const CMD_GET_ALBUMART: usize = 29;
const PROPERTY_STATE: usize = 0x40;
const STATE_PLAYING: usize = 2;
const NOTIFY_TRACK_INFO: usize = 1;
const NOTIFY_TRACK_START: usize = 2;
const NOTIFY_PROPERTY: usize = 3;

// Posted to this module's window.
const WM_CHECK: u32 = WM_APP + 1;
const WM_COMMAND_TO: u32 = WM_APP + 2;
const WM_READ_TRACK: u32 = WM_APP + 3;
const WM_READ_STATE: u32 = WM_APP + 4;

/// How long AIMP gets to answer (ms).
const ANSWER_MS: u32 = 1000;
/// Covers bigger than this are ignored.
const MAX_COVER: usize = 32 << 20;

/// What AIMP plays.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    /// The cover, as an image file.
    pub cover: Option<std::sync::Arc<Vec<u8>>>,
}

/// This module's window, once its thread runs.
static WINDOW: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// AIMP's window, while it runs.
    static AIMP: Cell<isize> = const { Cell::new(0) };
    static TRACK: RefCell<Track> = RefCell::default();
    /// A read is already posted: notices come in bursts.
    static READ_POSTED: Cell<bool> = const { Cell::new(false) };
}

/// Starts the thread. What AIMP plays goes to `media::set_aimp`.
pub fn start() {
    let _ = std::thread::Builder::new()
        .name("beckon-aimp".into())
        .spawn(|| unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: module.into(),
                lpszClassName: w!("BeckonAimp"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BeckonAimp"),
                PCWSTR::null(),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(module.into()),
                None,
            );
            let Ok(window) = window else {
                tracing::warn!("no window to talk to AIMP with");
                return;
            };
            WINDOW.store(window.0 as isize, Ordering::Release);
            check();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        });
}

fn post(msg: u32, wparam: usize) {
    let h = WINDOW.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(crate::util::isize_to_hwnd(h)),
                msg,
                WPARAM(wparam),
                LPARAM(0),
            );
        }
    }
}

/// AIMP may have started or closed (windows changed, or a menu opens).
pub fn check() {
    post(WM_CHECK, 0);
}

/// A media button of AIMP's row.
pub fn command(c: Cmd) {
    let id = match c {
        Cmd::PlayPause => CMD_PLAYPAUSE,
        Cmd::Next => CMD_NEXT,
        Cmd::Previous => CMD_PREV,
    };
    post(WM_COMMAND_TO, id);
}

/// AIMP's program file, while it runs. Starting it again shows its window,
/// also from the tray.
pub fn exe() -> Option<String> {
    unsafe {
        let h = FindWindowW(REMOTE, None).ok()?;
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        crate::util::exe_of_pid(pid)
    }
}

/// Asks AIMP something; `None` if it isn't there or doesn't answer in time.
/// Messages AIMP sends meanwhile are handled inside this call, so no borrow of
/// this module's state may be held across it.
fn ask(msg: u32, wparam: usize, lparam: isize) -> Option<usize> {
    let aimp = AIMP.with(Cell::get);
    if aimp == 0 {
        return None;
    }
    let mut answer = 0usize;
    let r = unsafe {
        SendMessageTimeoutW(
            crate::util::isize_to_hwnd(aimp),
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            ANSWER_MS,
            Some(&mut answer),
        )
    };
    (r.0 != 0).then_some(answer)
}

/// Finds AIMP, or notices that it's gone.
fn find(own: HWND) {
    let now = unsafe { FindWindowW(REMOTE, None) }.map_or(0, |h| h.0 as isize);
    if AIMP.with(|a| a.replace(now)) == now {
        return;
    }
    TRACK.with(|t| t.take());
    if now == 0 {
        tracing::info!("AIMP closed");
        crate::media::set_aimp(None);
        return;
    }
    tracing::info!("AIMP found");
    if ask(WM_AIMP_COMMAND, CMD_REGISTER_NOTIFY, own.0 as isize).is_none() {
        // Still starting, or hung: try again at the next check.
        tracing::warn!("AIMP did not answer");
        AIMP.with(|a| a.set(0));
        crate::media::set_aimp(None);
        return;
    }
    read_track(own);
}

fn read_state() -> bool {
    ask(WM_AIMP_PROPERTY, PROPERTY_STATE, 0) == Some(STATE_PLAYING)
}

fn read_track(own: HWND) {
    let Some((title, artist)) = shared_info().as_deref().and_then(parse) else {
        return;
    };
    let playing = read_state();
    let new = TRACK.with(|t| {
        let mut t = t.borrow_mut();
        let new = t.title != title || t.artist != artist;
        if new {
            t.cover = None;
        }
        (t.title, t.artist, t.playing) = (title, artist, playing);
        new
    });
    // The cover arrives as a WM_COPYDATA, usually before this returns.
    if ask(WM_AIMP_COMMAND, CMD_GET_ALBUMART, own.0 as isize) == Some(0) && !new {
        TRACK.with(|t| t.borrow_mut().cover = None);
    }
    publish();
}

fn publish() {
    crate::media::set_aimp(Some(TRACK.with(|t| t.borrow().clone())));
}

/// A copy of AIMP's shared memory.
fn shared_info() -> Option<Vec<u8>> {
    unsafe {
        let map = OpenFileMappingW(FILE_MAP_READ.0, false, REMOTE).ok()?;
        let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, MAP_SIZE);
        let copy = (!view.Value.is_null()).then(|| {
            let mut b = vec![0u8; MAP_SIZE];
            std::ptr::copy_nonoverlapping(view.Value as *const u8, b.as_mut_ptr(), MAP_SIZE);
            let _ = UnmapViewOfFile(view);
            b
        });
        let _ = CloseHandle(map);
        copy
    }
}

/// Title and artist from AIMP's shared memory: a packed header with the
/// lengths of six texts, which follow it without separators. A track without
/// a title goes by its file name. `None` if the lengths make no sense.
fn parse(b: &[u8]) -> Option<(String, String)> {
    const HEADER: usize = 88;
    let num = |at: usize| {
        let n = b.get(at..at + 4)?;
        Some(u32::from_le_bytes([n[0], n[1], n[2], n[3]]) as usize)
    };
    // Album, artist, date, file name, genre, title.
    let mut at = HEADER;
    let mut texts: [String; 6] = Default::default();
    for (i, text) in texts.iter_mut().enumerate() {
        let len = num(40 + 4 * i)?;
        let end = at.checked_add(len.checked_mul(2)?)?;
        // Very long names don't fit; what doesn't is left out.
        let part = b.get(at.min(b.len())..end.min(b.len()))?;
        let units: Vec<u16> = part
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        *text = String::from_utf16_lossy(&units)
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string();
        at = end;
    }
    let [_, artist, _, file, _, title] = texts;
    if !title.is_empty() {
        return Some((title, artist));
    }
    let name = file.rsplit(['\\', '/']).next().unwrap_or_default();
    let name = name.rsplit_once('.').map_or(name, |(n, _)| n);
    Some((name.to_string(), artist))
}

unsafe extern "system" fn wndproc(own: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CHECK => find(own),
        WM_COMMAND_TO => {
            find(own);
            let ok = ask(WM_AIMP_COMMAND, wparam.0, 0).is_some();
            tracing::info!("media button {} sent to AIMP: answered {ok}", wparam.0);
        }
        // AIMP is waiting for these to return: ask it back only afterwards.
        WM_AIMP_NOTIFY => match wparam.0 {
            NOTIFY_TRACK_INFO | NOTIFY_TRACK_START if !READ_POSTED.with(|p| p.replace(true)) => {
                post(WM_READ_TRACK, 0);
            }
            NOTIFY_PROPERTY if lparam.0 as usize == PROPERTY_STATE => post(WM_READ_STATE, 0),
            _ => {}
        },
        WM_READ_TRACK => {
            READ_POSTED.with(|p| p.set(false));
            read_track(own);
        }
        WM_READ_STATE => {
            let playing = read_state();
            TRACK.with(|t| t.borrow_mut().playing = playing);
            publish();
        }
        WM_COPYDATA => {
            let data = lparam.0 as *const COPYDATASTRUCT;
            if data.is_null() || (*data).dwData != ALBUMART_ID || AIMP.with(Cell::get) == 0 {
                return LRESULT(0);
            }
            let (from, len) = ((*data).lpData as *const u8, (*data).cbData as usize);
            let cover = (!from.is_null() && len > 0 && len <= MAX_COVER)
                .then(|| std::sync::Arc::new(std::slice::from_raw_parts(from, len).to_vec()));
            TRACK.with(|t| t.borrow_mut().cover = cover);
            publish();
            return LRESULT(1);
        }
        _ => return DefWindowProcW(own, msg, wparam, lparam),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(texts: [&str; 6]) -> Vec<u8> {
        let mut b = vec![0u8; MAP_SIZE];
        let mut at = 88;
        for (i, t) in texts.iter().enumerate() {
            let units: Vec<u16> = t.encode_utf16().collect();
            b[40 + 4 * i..44 + 4 * i].copy_from_slice(&(units.len() as u32).to_le_bytes());
            for u in units {
                if at + 2 <= b.len() {
                    b[at..at + 2].copy_from_slice(&u.to_le_bytes());
                }
                at += 2;
            }
        }
        b
    }

    #[test]
    fn reads_title_and_artist() {
        let b = memory(["Al", "Dysmn", "2024", "C:\\m\\x.opus", "", "Orion ☆"]);
        assert_eq!(parse(&b), Some(("Orion ☆".into(), "Dysmn".into())));
    }

    #[test]
    fn an_untitled_track_goes_by_its_file() {
        let b = memory(["", "", "", "C:\\Music\\My.Song.opus", "", ""]);
        assert_eq!(parse(&b), Some(("My.Song".into(), String::new())));
        assert_eq!(
            parse(&vec![0; MAP_SIZE]),
            Some((String::new(), String::new()))
        );
    }

    #[test]
    fn bad_lengths_do_no_harm() {
        let mut b = memory(["", "A", "", "", "", "T"]);
        b[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse(&b), Some((String::new(), String::new())));
        assert_eq!(parse(&b[..50]), None);
        let long = "x".repeat(2000);
        assert_eq!(
            parse(&memory(["", "A", "", &long, "", "T"])).unwrap().1,
            "A"
        );
    }
}
