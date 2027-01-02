//! Tells whether Windows' notifications may have changed, without asking for
//! them: reading the list costs about 70 ms of CPU, which every 3 seconds was
//! the most expensive thing Beckon did all day.
//!
//! Windows keeps them in an SQLite database, whose `-shm` file begins with
//! counters that go up with every change. They don't say what changed, and no
//! notification is read here. Windows doesn't promise any of this, so the
//! list is still read every 30 seconds, and once such a read finds a
//! notification the counters didn't tell of, they are no longer trusted.

use std::io::Read;
use std::time::{Duration, Instant};

/// The start of the file. SQLite locks single bytes further on.
type Counters = [u8; 48];

/// The longest time without reading the list. A little less than what the
/// timer waits, which may be early.
const SAFETY: Duration = Duration::from_millis(29_500);
/// How much later the counters may tell of a notification that is there.
const LATE: Duration = Duration::from_secs(2);

pub fn counters() -> Option<Counters> {
    let dir = crate::paths::env_folder("LOCALAPPDATA").join(r"Microsoft\Windows\Notifications");
    let mut file = std::fs::File::open(dir.join("wpndatabase.db-shm")).ok()?;
    let mut c = [0; 48];
    file.read_exact(&mut c).ok()?;
    Some(c)
}

/// Decides when the list has to be read.
#[derive(Default)]
pub struct Watch {
    /// The counters before the last read, and when that was.
    last: Option<(Counters, Instant)>,
    /// Read once more: the last change may not have been through yet.
    again: bool,
    /// When a read found a notification the counters hadn't told of.
    doubt: Option<Instant>,
    /// They told of one before.
    proven: bool,
    /// They missed one.
    broken: bool,
}

impl Watch {
    pub fn due(&mut self, now: Instant, counters: Option<Counters>) -> bool {
        let (Some(c), Some((last, at))) = (counters, self.last) else {
            return true;
        };
        let changed = c != last;
        if changed {
            self.doubt = None;
        } else if self.doubt.is_some_and(|t| now - t >= LATE) && !self.broken {
            tracing::warn!("Windows' notification store missed one; reading every time again");
            self.broken = true;
        }
        self.broken || self.again || changed || now - at >= SAFETY
    }

    /// The list was read, with these counters before it. `new`: it has a
    /// notification that wasn't in the one before.
    pub fn read(&mut self, now: Instant, counters: Option<Counters>, new: bool) {
        let Some(c) = counters else {
            self.last = None;
            return;
        };
        if let Some((last, _)) = self.last {
            let changed = c != last;
            if new && changed && !self.proven {
                tracing::info!("Windows' notification store tells of new notifications");
                self.proven = true;
            }
            if new && !changed && !self.again {
                self.doubt = Some(now);
            }
            self.again = changed;
        }
        self.last = Some((c, now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Option<Counters> = Some([1; 48]);
    const B: Option<Counters> = Some([2; 48]);

    fn at(start: Instant, s: u64) -> Instant {
        start + Duration::from_secs(s)
    }

    #[test]
    fn reads_after_a_change_and_every_30_seconds() {
        let (t, mut w) = (Instant::now(), Watch::default());
        assert!(w.due(t, A));
        w.read(t, A, true);
        assert!(!w.due(at(t, 3), A));
        assert!(w.due(at(t, 6), B));
        w.read(at(t, 6), B, true);
        // Once more, then not until the 30 seconds are over.
        assert!(w.due(at(t, 9), B));
        w.read(at(t, 9), B, false);
        assert!(!w.due(at(t, 12), B));
        assert!(!w.due(at(t, 36), B));
        assert!(w.due(at(t, 39), B));
        assert!(!w.broken && w.proven);
    }

    #[test]
    fn a_missed_notification_ends_the_trust() {
        let (t, mut w) = (Instant::now(), Watch::default());
        w.read(t, A, false);
        w.read(at(t, 30), A, true);
        assert!(!w.due(at(t, 31), A));
        assert!(w.due(at(t, 33), A));
        w.read(at(t, 33), A, false);
        assert!(w.due(at(t, 36), A) && w.broken);
    }

    #[test]
    fn counters_that_come_a_moment_later_are_fine() {
        let (t, mut w) = (Instant::now(), Watch::default());
        w.read(t, A, false);
        w.read(at(t, 30), A, true);
        assert!(w.due(at(t, 33), B));
        w.read(at(t, 33), B, false);
        w.read(at(t, 36), B, false);
        assert!(!w.due(at(t, 39), B) && !w.broken);
    }

    #[test]
    fn without_the_file_every_look_reads() {
        let (t, mut w) = (Instant::now(), Watch::default());
        for s in 0..4 {
            assert!(w.due(at(t, s), None));
            w.read(at(t, s), None, true);
        }
    }
}
