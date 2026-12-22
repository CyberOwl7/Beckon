//! Do not disturb on a schedule and during full-screen apps (`[dnd]`).
//!
//! Beckon only acts when the schedule starts or ends (or a full-screen app
//! comes or goes), so turning Do not disturb on or off by hand in between is
//! respected. At the end it turns Do not disturb off only if Beckon turned it on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::config::DndCfg;

static CFG: Mutex<Option<DndCfg>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Applies the settings; starts the watcher when anything is on.
pub fn apply(cfg: &DndCfg) {
    let on = cfg.schedule || cfg.fullscreen;
    if let Ok(mut c) = CFG.lock() {
        *c = on.then(|| cfg.clone());
    }
    if on && !RUNNING.swap(true, Ordering::SeqCst) {
        let _ = std::thread::Builder::new().name("dnd".into()).spawn(watch);
    }
}

/// Marks that Beckon turned Do not disturb on, so a restart (or a reboot
/// in between) still turns it back off when the schedule ends.
fn ours_marker() -> std::path::PathBuf {
    crate::paths::config_dir().join("dnd-on-by-beckon")
}

fn set_ours(on: bool) -> bool {
    let p = ours_marker();
    if on {
        let _ = std::fs::write(&p, b"");
    } else {
        let _ = std::fs::remove_file(&p);
    }
    on
}

/// How long after Windows refused a change it is tried again.
const RETRY: Duration = Duration::from_secs(60);

/// Turns Do not disturb on or off. False if Windows didn't do it.
fn switch(on: bool) -> bool {
    match crate::toggles::dnd() {
        Some(now) => now == on || crate::toggles::toggle_dnd(),
        None => false,
    }
}

fn watch() {
    let mut ours = ours_marker().exists();
    // As if it was wanted while ours, so it goes off once it no longer is.
    let mut wanted = ours;
    // Windows refused a change: when to try it again.
    let mut retry: Option<Instant> = None;
    loop {
        let Some(cfg) = CFG.lock().ok().and_then(|c| c.clone()) else {
            // Turned off: undo our own change, then stop.
            if ours && !switch(false) {
                std::thread::sleep(RETRY);
                continue;
            }
            ours = set_ours(false);
            wanted = false;
            RUNNING.store(false, Ordering::SeqCst);
            // Turned back on meanwhile: keep going.
            if CFG.lock().ok().is_some_and(|c| c.is_some()) && !RUNNING.swap(true, Ordering::SeqCst)
            {
                continue;
            }
            return;
        };
        let want = (cfg.schedule && in_schedule(&cfg))
            || (cfg.fullscreen && crate::gamemode::fullscreen_now());
        if want != wanted && retry.is_none_or(|t| Instant::now() >= t) {
            // On by hand already: leave it, then and at the end.
            let by_hand = want && crate::toggles::dnd() == Some(true);
            let done = if by_hand || !(want || ours) {
                true
            } else {
                let ok = switch(want);
                tracing::info!(ok, on = want, "do not disturb (schedule or full screen)");
                if ok {
                    ours = set_ours(want);
                }
                ok
            };
            if done {
                wanted = want;
            }
            retry = (!done).then(|| Instant::now() + RETRY);
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// "22:30" -> minutes after midnight.
fn minutes(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn day_ok(days: &str, weekday: u16) -> bool {
    match days {
        "weekdays" => (1..=5).contains(&weekday),
        "weekends" => weekday == 0 || weekday == 6,
        _ => true,
    }
}

fn in_schedule(cfg: &DndCfg) -> bool {
    let (Some(start), Some(end)) = (minutes(&cfg.start), minutes(&cfg.end)) else {
        return false;
    };
    let t = unsafe { GetLocalTime() };
    in_window(
        start,
        end,
        t.wHour as u32 * 60 + t.wMinute as u32,
        t.wDayOfWeek,
        &cfg.days,
    )
}

/// Whether `now` (minutes, on weekday `wd`, 0 = Sunday) is inside start..end;
/// an overnight span belongs to the day it starts on.
fn in_window(start: u32, end: u32, now: u32, wd: u16, days: &str) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        return (start..end).contains(&now) && day_ok(days, wd);
    }
    if now >= start {
        day_ok(days, wd)
    } else if now < end {
        day_ok(days, (wd + 6) % 7)
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        // 22:00-07:00, Friday night counts as a weekday night.
        assert!(in_window(1320, 420, 1400, 5, "weekdays"));
        assert!(in_window(1320, 420, 60, 6, "weekdays"));
        assert!(!in_window(1320, 420, 60, 0, "weekdays"));
        assert!(!in_window(1320, 420, 600, 2, "every"));
        assert!(in_window(540, 1020, 600, 2, "weekdays"));
        assert_eq!(minutes("7:05"), Some(425));
    }
}
