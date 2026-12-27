//! What Beckon noticed and did in the last minutes, for a problem report: a
//! fault is often gone, or changed by opening Settings, when it is reported.
//!
//! Kept in memory only, and only written when something happens anyway. The
//! entries look like log lines ("message field=value"), so the report's filter
//! knows them. No window titles, no typed text.

use std::collections::VecDeque;
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindowVisible};

const KEEP: usize = 500;

struct Entry {
    at: SYSTEMTIME,
    text: String,
    /// How often it came in a row, and when last.
    times: u32,
    last: SYSTEMTIME,
}

static TRAIL: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

fn push(list: &mut VecDeque<Entry>, at: SYSTEMTIME, text: String) {
    if let Some(e) = list.back_mut().filter(|e| e.text == text) {
        e.times += 1;
        e.last = at;
        return;
    }
    if list.len() >= KEEP {
        list.pop_front();
    }
    list.push_back(Entry {
        at,
        text,
        times: 1,
        last: at,
    });
}

/// Something happened.
pub fn note(text: impl Into<String>) {
    let at = unsafe { GetSystemTime() };
    // Nothing waits for this: rather lose an entry.
    if let Ok(mut t) = TRAIL.try_lock() {
        push(&mut t, at, text.into());
    }
}

/// One of Beckon's panels is about to open or close.
pub fn panel(hwnd: HWND, opens: bool) {
    let up = unsafe { IsWindowVisible(hwnd) }.as_bool();
    if up == opens {
        return;
    }
    let class = crate::util::class_name(hwnd);
    let name = class.strip_prefix("Beckon.").unwrap_or(&class);
    // These come and go with the pointer.
    if !matches!(name, "Tip" | "Preview") {
        note(format!("{name} {}", if opens { "opens" } else { "closes" }));
    }
}

/// Another window got the focus.
pub fn focus(hwnd: HWND) {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    // The file name only; the report needs no more.
    let exe = crate::util::exe_of_pid(pid).unwrap_or_default();
    let exe = exe.rsplit('\\').next().unwrap_or_default();
    let looks = crate::gamemode::explain_where_it_is(hwnd).join(", ");
    note(format!("focus app={exe} looks={looks}"));
}

fn clock(t: SYSTEMTIME) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// The entries, oldest first: (time in UTC, text, "" or how often).
pub fn entries() -> Vec<(String, String, String)> {
    let Ok(t) = TRAIL.lock() else {
        return Vec::new();
    };
    t.iter()
        .map(|e| {
            let more = match e.times {
                1 => String::new(),
                n => format!(" ({n} times until {})", clock(e.last)),
            };
            (clock(e.at), e.text.clone(), more)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_and_counts_repeats() {
        let mut t = VecDeque::new();
        for i in 0..KEEP + 5 {
            push(&mut t, SYSTEMTIME::default(), format!("{i}"));
        }
        assert_eq!((t.len(), t[0].text.as_str()), (KEEP, "5"));
        push(&mut t, SYSTEMTIME::default(), format!("{}", KEEP + 4));
        assert_eq!((t.len(), t[KEEP - 1].times), (KEEP, 2));
    }
}
