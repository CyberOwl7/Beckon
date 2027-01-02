//! Remembers what is opened from the menus and the bar, and which apps'
//! windows are used however they came to the front, so that search lists it
//! higher the next time: what it is (an app, a file, a Settings page), how
//! often it was used and when last. What was typed and what windows say in
//! their titles is never kept. It stays on this PC, in
//! `%LOCALAPPDATA%\Beckon\opened.toml`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// The most that frequent use adds to a search score. Less than a whole class
/// of better matches is worth, so what fits clearly better still comes first.
const MOST: f32 = 220.0;
/// What was used just now gets this on top, half of it a day later.
const RECENT: f32 = 80.0;
const RECENT_FADES_IN_DAYS: f32 = 1.0;
/// Opened this often, something gets half of that.
const HALF_AT: f32 = 3.0;
/// What isn't opened any more counts half as much after this many days.
const FADES_IN_DAYS: f32 = 30.0;
/// A window counts as used after this many seconds in front: the ones passed
/// on the way to another don't.
const USED_AFTER: u64 = 5;
/// A use counts this much of an opening, and as much again for every half
/// hour in front (of the first few).
const USE: f32 = 0.25;
const LONG_USE: u64 = 30 * 60;
const MOST_LONG_USES: u64 = 3;
/// Going back to an app within this time is still the same use.
const SAME_USE: u64 = 15 * 60;
/// Uses are written to disk at most this often. Openings are at once.
const SAVE_USES_EVERY: u64 = 10 * 60;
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
        self.add_some(item, 1.0, now);
    }

    /// A window of the app `item` was in front for `secs`, until `now`.
    fn used(&mut self, item: &str, secs: u64, now: u64) {
        if secs < USED_AFTER {
            return;
        }
        let since = now.saturating_sub(secs);
        let again = self
            .items
            .get(item)
            .is_some_and(|u| since.saturating_sub(u.last) < SAME_USE);
        let parts = u64::from(!again) + (secs / LONG_USE).min(MOST_LONG_USES);
        self.add_some(item, USE * parts as f32, now);
    }

    fn add_some(&mut self, item: &str, much: f32, now: u64) {
        let count = self.items.get(item).map_or(0.0, |u| u.count_at(now)) + much;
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

    /// `last`: when it was last used as far as others know (0 if they don't).
    fn boost(&self, item: &str, last: u64, now: u64) -> u32 {
        let uses = self.items.get(item);
        let c = uses.map_or(0.0, |u| u.count_at(now));
        let often = MOST * c / (c + HALF_AT);
        let last = uses.map_or(0, |u| u.last).max(last);
        let days = now.saturating_sub(last) as f32 / 86_400.0;
        let recent = RECENT * 0.5f32.powf(days / RECENT_FADES_IN_DAYS);
        (often + recent).round() as u32
    }

    fn latest(&self) -> Vec<(String, u64)> {
        let mut all: Vec<_> = self
            .items
            .iter()
            .map(|(k, u)| (k.clone(), u.last))
            .collect();
        all.sort_by_key(|(_, last)| std::cmp::Reverse(*last));
        all
    }

    /// Puts what is known under several names of one thing together under the
    /// name `to` gives for them (None: keep it). True if anything changed.
    fn rename(&mut self, to: impl Fn(&str) -> Option<String>) -> bool {
        let renamed: Vec<(String, String)> = self
            .items
            .keys()
            .filter_map(|k| to(k).filter(|n| n != k).map(|n| (k.clone(), n)))
            .collect();
        for (from, to) in &renamed {
            let Some(old) = self.items.remove(from) else {
                continue;
            };
            let both = match self.items.get(to) {
                Some(u) => {
                    let last = u.last.max(old.last);
                    let count = u.count_at(last) + old.count_at(last);
                    Uses { count, last }
                }
                None => old,
            };
            self.items.insert(to.clone(), both);
        }
        !renamed.is_empty()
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

/// A window of the app `item` was in front for `secs`, until now.
pub fn used(item: &str, secs: u64) {
    static SAVED: AtomicU64 = AtomicU64::new(0);
    if item.is_empty() || secs < USED_AFTER || !ON.load(Relaxed) {
        return;
    }
    let now = crate::util::now_secs();
    with(|o| o.used(&item.to_lowercase(), secs, now));
    if now.saturating_sub(SAVED.load(Relaxed)) >= SAVE_USES_EVERY {
        SAVED.store(now, Relaxed);
        save();
    }
}

/// See `Opened::rename`. Names are lower case.
pub fn rename(to: impl Fn(&str) -> Option<String>) {
    if with(|o| o.rename(to)) {
        save();
    }
}

/// What to add to the search score of something, for how often it is used and
/// how lately.
pub fn boost(item: &str) -> u32 {
    boost_since(item, 0)
}

/// The same for something also known to be last used at `last` (Unix time).
pub fn boost_since(item: &str, last: u64) -> u32 {
    if !ON.load(Relaxed) {
        return 0;
    }
    with(|o| o.boost(&item.to_lowercase(), last, crate::util::now_secs()))
}

/// What was used last, newest first: in lower case, with when (Unix time).
pub fn latest() -> Vec<(String, u64)> {
    if !ON.load(Relaxed) {
        return Vec::new();
    }
    with(|o| o.latest())
}

/// Forgets one thing, by its name in `latest`.
pub fn forget_one(item: &str) {
    if with(|o| o.items.remove(item)).is_some() {
        save();
    }
}

/// How many things it remembers.
pub fn count() -> usize {
    with(|o| o.items.len())
}

/// Forgets everything. Returns what brings it back.
pub fn forget() -> impl FnOnce() {
    let old = with(std::mem::take);
    save();
    move || {
        with(|o| {
            // What was opened meanwhile stays too.
            for (item, uses) in old.items {
                o.items.entry(item).or_insert(uses);
            }
        });
        save();
    }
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
    fn the_latest_come_first() {
        let mut o = Opened::default();
        o.add("old", DAY);
        o.add("new", 3 * DAY);
        o.add("often", 2 * DAY);
        o.add("often", 2 * DAY);
        let names: Vec<String> = o.latest().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["new", "often", "old"]);
    }

    #[test]
    fn what_is_opened_more_often_or_later_comes_first() {
        let mut o = Opened::default();
        let now = 1000 * DAY;
        o.add("a", now);
        assert_eq!(o.boost("b", 0, now), 0);
        let once = o.boost("a", 0, now);
        o.add("a", now);
        let twice = o.boost("a", 0, now);
        assert!(once > 0 && twice > once);
        assert!(o.boost("a", 0, now + 60 * DAY) < once);
        // An hour ago beats three days ago, also if only others know of it.
        assert!(o.boost("a", 0, now + DAY / 24) > o.boost("a", 0, now + 3 * DAY) + 50);
        assert!(o.boost("b", now, now) > o.boost("b", now - 3 * DAY, now) + 50);
        // Every day for a year: a lot, but never more than the most.
        for d in 0..365 {
            o.add("c", now + d * DAY);
        }
        let most = o.boost("c", 0, now + 365 * DAY);
        assert!(most > 200 && most <= (MOST + RECENT) as u32);
    }

    #[test]
    fn windows_used_count_but_not_those_passed_by() {
        let count = |o: &Opened| o.items.get("a").map_or(0.0, |u| u.count);
        let mut o = Opened::default();
        let mut now = 1000 * DAY;
        o.used("a", USED_AFTER - 1, now);
        assert_eq!(count(&o), 0.0);
        o.used("a", 60, now);
        assert_eq!(count(&o), USE);
        // Back a minute later: the same use, only later.
        now += 120;
        o.used("a", 60, now);
        assert!((count(&o) - USE).abs() < 0.01);
        assert_eq!(o.items["a"].last, now);
        // The rest of the day in it, and the night: more, but not endlessly.
        now += DAY;
        o.used("a", DAY / 2, now);
        assert!(count(&o) > 4.0 * USE && count(&o) < 1.5);
    }

    #[test]
    fn names_of_one_app_come_together() {
        let mut o = Opened::default();
        o.add("a.lnk", DAY);
        o.add("a", DAY);
        o.add("b", DAY);
        let to = |k: &str| (k == "a.lnk").then(|| "a".to_string());
        assert!(o.rename(to));
        assert_eq!(o.items["a"].count, 2.0);
        assert_eq!(o.items.len(), 2);
        assert!(!o.rename(to));
    }

    #[test]
    fn a_habit_does_not_beat_a_much_better_match() {
        let score = |q, t| crate::search::score(q, t).unwrap();
        let most = (MOST + RECENT) as u32;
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
