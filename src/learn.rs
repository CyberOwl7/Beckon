//! Remembers what is opened from the menus and the bar, so that search lists
//! it higher the next time: what it is (an app, a file, a Settings page), how
//! often it was opened and when last. What was typed is never kept. It stays
//! on this PC, in `%LOCALAPPDATA%\Beckon\opened.toml`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// The most a habit adds to a search score. Less than a whole class of better
/// matches is worth, so what fits clearly better still comes first.
const MOST: f32 = 250.0;
/// Opened this often, something gets half of that.
const HALF_AT: f32 = 3.0;
/// What isn't opened any more counts half as much after this many days.
const FADES_IN_DAYS: f32 = 30.0;
/// More than this many things, and the least used are forgotten.
const KEEP: usize = 400;

static ON: AtomicBool = AtomicBool::new(true);
static OPENED: Mutex<Option<Opened>> = Mutex::new(None);

/// One thing that was opened.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Uses {
    /// How often, as of `last`: older times count less.
    count: f32,
    /// Unix time.
    last: u64,
}

impl Uses {
    fn count_at(&self, now: u64) -> f32 {
        let days = now.saturating_sub(self.last) as f32 / 86_400.0;
        self.count * 0.5f32.powf(days / FADES_IN_DAYS)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Opened {
    #[serde(default)]
    items: BTreeMap<String, Uses>,
}

impl Opened {
    fn load(path: &Path) -> Opened {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn add(&mut self, item: &str, now: u64) {
        let count = self.items.get(item).map_or(0.0, |u| u.count_at(now)) + 1.0;
        self.items
            .insert(item.to_string(), Uses { count, last: now });
        if self.items.len() > KEEP {
            let least = self
                .items
                .iter()
                .filter(|(k, _)| *k != item)
                .min_by(|a, b| a.1.count_at(now).total_cmp(&b.1.count_at(now)))
                .map(|(k, _)| k.clone());
            if let Some(k) = least {
                self.items.remove(&k);
            }
        }
    }

    fn boost(&self, item: &str, now: u64) -> u32 {
        let c = self.items.get(item).map_or(0.0, |u| u.count_at(now));
        (MOST * c / (c + HALF_AT)).round() as u32
    }
}

fn with<R>(f: impl FnOnce(&mut Opened) -> R) -> R {
    let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    f(opened.get_or_insert_with(|| Opened::load(&crate::paths::opened_file())))
}

/// "Learn from what you open" on or off. Off, nothing is added or used.
pub fn set_enabled(on: bool) {
    ON.store(on, Relaxed);
}

/// Something was opened: a program, file, address or `shell:` target.
pub fn opened(item: &str) {
    if item.is_empty() || !ON.load(Relaxed) {
        return;
    }
    with(|o| o.add(&item.to_lowercase(), crate::util::now_secs()));
    save();
}

/// What to add to the search score of something, for how often it is opened.
pub fn boost(item: &str) -> u32 {
    if !ON.load(Relaxed) {
        return 0;
    }
    with(|o| o.boost(&item.to_lowercase(), crate::util::now_secs()))
}

/// How many things it remembers.
pub fn count() -> usize {
    with(|o| o.items.len())
}

/// Forgets everything.
pub fn forget() {
    with(|o| o.items.clear());
    save();
}

/// Writes the file on another thread. The one that comes last writes the
/// newest list, whatever order they run in.
fn save() {
    static WRITING: Mutex<()> = Mutex::new(());
    let _ = std::thread::Builder::new()
        .name("beckon-opened".into())
        .spawn(|| {
            let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
            let written = toml::to_string(&with(|o| o.clone()))
                .map_err(std::io::Error::other)
                .and_then(|t| crate::util::write_atomic(&crate::paths::opened_file(), t));
            if let Err(e) = written {
                tracing::warn!("what was opened could not be saved: {e}");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    #[test]
    fn what_is_opened_more_often_or_later_comes_first() {
        let mut o = Opened::default();
        let now = 1000 * DAY;
        o.add("a", now);
        assert_eq!(o.boost("b", now), 0);
        let once = o.boost("a", now);
        o.add("a", now);
        let twice = o.boost("a", now);
        assert!(once > 0 && twice > once);
        assert!(o.boost("a", now + 60 * DAY) < once);
        // Every day for a year: a lot, but never more than the most.
        for d in 0..365 {
            o.add("c", now + d * DAY);
        }
        let most = o.boost("c", now + 365 * DAY);
        assert!(most > 200 && most <= MOST as u32);
    }

    #[test]
    fn a_habit_does_not_beat_a_much_better_match() {
        let score = |q, t| crate::search::score(q, t).unwrap();
        let most = MOST as u32;
        // Letters scattered in a name stay below a name that starts with them.
        assert!(score("ffx", "Firefox") + most < score("ffx", "FFXIV"));
        // But the usual "code" may come before another app's first word.
        assert!(score("code", "Visual Studio Code") + most > score("code", "Code Writer"));
    }

    #[test]
    fn the_least_used_are_forgotten() {
        let mut o = Opened::default();
        o.add("often", DAY);
        o.add("often", DAY);
        for i in 0..KEEP + 20 {
            o.add(&format!("once {i}"), DAY);
        }
        assert_eq!(o.items.len(), KEEP);
        assert!(o.items.contains_key("often"));
    }

    #[test]
    fn the_list_survives_its_file() {
        let mut o = Opened::default();
        o.add(r"c:\program files\my app\app.exe", 5);
        let text = toml::to_string(&o).unwrap();
        assert_eq!(toml::from_str::<Opened>(&text).unwrap(), o);
    }
}
