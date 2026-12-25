//! The app badges on the bar, kept on disk while they show, so that they are
//! still there after Beckon restarts (an update, a crash, a pause): most apps
//! only send a badge when it changes. Only the small pictures and which window
//! each belongs to are kept, in `%LOCALAPPDATA%\Beckon\badges.toml`.

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Badges from before a longer break are not shown again: the app may have
/// changed its badge meanwhile, and would not say so.
const LONGEST_BREAK_SECS: u64 = 2 * 60;
/// Pixels a badge may be wide and high (they are 16 to 48).
const LARGEST: i32 = 256;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// Unix time when Beckon stopped taking badges; 0 while it does.
    left: u64,
    badges: Vec<SavedBadge>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedBadge {
    window: i64,
    /// The window's process and when it started: handles are used again.
    process: u32,
    started: u64,
    picture: Picture,
}

/// An icon's pixels: straight-alpha BGRA from the top row down, as hex.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Picture {
    width: i32,
    height: i32,
    pixels: String,
}

/// Writes down the badges `shown` now.
pub fn save(shown: &[(isize, HICON)], leaving: bool) {
    let badges = shown
        .iter()
        .filter_map(|&(window, icon)| {
            let (process, started) = owner(window)?;
            Some(SavedBadge {
                window: window as i64,
                process,
                started,
                picture: picture_of(icon)?,
            })
        })
        .collect();
    let left = if leaving { crate::util::now_secs() } else { 0 };
    let path = crate::paths::badges_file();
    let written = toml::to_string(&Saved { left, badges })
        .map_err(std::io::Error::other)
        .and_then(|t| crate::util::write_atomic(&path, t));
    if let Err(e) = written {
        tracing::warn!("could not save the app badges: {e}");
    }
}

/// The badges of the last Beckon whose windows are still there, with icons
/// that are the caller's; none if it stopped too long ago.
pub fn load() -> Vec<(isize, HICON)> {
    let saved: Saved = std::fs::read_to_string(crate::paths::badges_file())
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default();
    if saved.badges.is_empty() {
        return Vec::new();
    }
    // After a crash only the guard knows when it was.
    let crash = crate::state::State::load().crashes.last().copied();
    if !just_now(saved.left.max(crash.unwrap_or(0)), crate::util::now_secs()) {
        return Vec::new();
    }
    let found: Vec<(isize, HICON)> = saved
        .badges
        .iter()
        .filter(|b| owner(b.window as isize) == Some((b.process, b.started)))
        .filter_map(|b| Some((b.window as isize, icon_of(&b.picture)?)))
        .collect();
    tracing::info!(count = found.len(), "app badges: shown again");
    found
}

fn just_now(stopped: u64, now: u64) -> bool {
    now.saturating_sub(stopped) <= LONGEST_BREAK_SECS
}

/// The process of a window and when it started; None if the window is gone.
fn owner(window: isize) -> Option<(u32, u64)> {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(crate::util::isize_to_hwnd(window), Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let started = crate::util::process_started(process);
        let _ = CloseHandle(process);
        Some((pid, started?))
    }
}

fn header(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // from the top row down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn picture_of(icon: HICON) -> Option<Picture> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(icon, &mut info) }.ok()?;
    let read = |bitmap: HBITMAP| -> Option<(i32, i32, Vec<u8>)> {
        let mut b = BITMAP::default();
        unsafe {
            GetObjectW(
                bitmap.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut b as *mut _ as *mut _),
            );
        }
        let (w, h) = (b.bmWidth, b.bmHeight);
        if !(1..=LARGEST).contains(&w) || !(1..=LARGEST).contains(&h) {
            return None;
        }
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let rows = unsafe {
            let dc = GetDC(None);
            let rows = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut header(w, h),
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, dc);
            rows
        };
        (rows == h).then_some((w, h, pixels))
    };
    let color = read(info.hbmColor);
    let mask = read(info.hbmMask);
    unsafe {
        let _ = DeleteObject(info.hbmColor.into());
        let _ = DeleteObject(info.hbmMask.into());
    }
    let (width, height, mut pixels) = color?;
    if pixels.chunks_exact(4).all(|p| p[3] == 0) {
        // An icon without alpha: its mask is black where it shows.
        let (_, _, mask) = mask.filter(|(w, h, _)| (*w, *h) == (width, height))?;
        for (p, m) in pixels.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
            p[3] = if m[0] == 0 { 255 } else { 0 };
        }
    }
    Some(Picture {
        width,
        height,
        pixels: pixels.iter().map(|b| format!("{b:02x}")).collect(),
    })
}

fn icon_of(p: &Picture) -> Option<HICON> {
    let pixels = p.bytes()?;
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(
            None,
            &header(p.width, p.height),
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
        .ok()?;
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        // The alpha says what shows: the mask is only there because it must be.
        let none = vec![0u8; ((p.width + 15) / 16 * 2 * p.height) as usize];
        let mask = CreateBitmap(p.width, p.height, 1, 1, Some(none.as_ptr() as *const _));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.ok()
    }
}

impl Picture {
    /// The pixels, if there are as many as its size says.
    fn bytes(&self) -> Option<Vec<u8>> {
        if !(1..=LARGEST).contains(&self.width) || !(1..=LARGEST).contains(&self.height) {
            return None;
        }
        let digits = self.pixels.as_bytes();
        if digits.len() != (self.width * self.height * 8) as usize {
            return None;
        }
        digits
            .chunks_exact(2)
            .map(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 16).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red_dot() -> Picture {
        let pixels = (0..16 * 16)
            .map(|i| if i % 3 == 0 { "2020f0ff" } else { "00000000" })
            .collect();
        Picture {
            width: 16,
            height: 16,
            pixels,
        }
    }

    #[test]
    fn a_badge_looks_the_same_after_a_restart() {
        let icon = icon_of(&red_dot()).unwrap();
        let picture = picture_of(icon).unwrap();
        unsafe {
            let _ = DestroyIcon(icon);
        }
        assert_eq!(picture, red_dot());
        let badge = SavedBadge {
            window: 0x1_0A2C,
            process: 42,
            started: 133_800_000_000_000_000,
            picture,
        };
        let text = toml::to_string(&Saved {
            left: 7,
            badges: vec![badge.clone()],
        })
        .unwrap();
        let back: Saved = toml::from_str(&text).unwrap();
        assert_eq!((back.left, back.badges), (7, vec![badge]));
    }

    #[test]
    fn a_damaged_file_gives_no_icon() {
        let cut = Picture {
            pixels: "2020f0ff".into(),
            ..red_dot()
        };
        assert!(cut.bytes().is_none());
        let huge = Picture {
            width: i32::MAX,
            ..red_dot()
        };
        assert!(huge.bytes().is_none());
    }

    #[test]
    fn old_badges_stay_away() {
        assert!(just_now(1000, 1003));
        assert!(!just_now(1000, 1000 + LONGEST_BREAK_SECS + 1));
        // Never stopped on purpose and no crash known: power loss.
        assert!(!just_now(0, 1_800_000_000));
    }
}
