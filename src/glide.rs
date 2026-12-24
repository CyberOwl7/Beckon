//! Things on a bar that move to a new place glide there: each frame asks where
//! to draw a thing whose place is `x`, and a thing whose place changed is
//! drawn on its way from where it was last seen. New things grow in.

use std::time::Instant;

use crate::anim::{Curve, GLIDE_MS};

/// Shorter moves happen at once (the clock's width changes every minute).
const MIN_MOVE: f32 = 3.0;
/// A new thing starts at this part of its size.
const BORN_SCALE: f32 = 0.6;

#[derive(Debug, Clone, Copy)]
struct Spot {
    key: u64,
    /// Where it belongs.
    x: f32,
    /// How far from there it was drawn when it last got a new place.
    from: f32,
    since: Option<Instant>,
    /// It appeared then, instead of moving.
    born: bool,
    seen: bool,
}

/// How to draw a thing right now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shift {
    pub dx: f32,
    pub scale: f32,
    pub opacity: f32,
}

impl Shift {
    pub const NONE: Shift = Shift {
        dx: 0.0,
        scale: 1.0,
        opacity: 1.0,
    };
}

#[derive(Debug, Default)]
pub struct Glide {
    spots: Vec<Spot>,
    /// Nothing was placed yet: the first frame shows everything in place.
    settled: bool,
    /// The time the last frame showed things at.
    shown: Option<Instant>,
}

impl Glide {
    /// Forgets where things were (the bar was hidden): the next frame shows
    /// them in place.
    pub fn clear(&mut self) {
        self.spots.clear();
        self.settled = false;
        self.shown = None;
    }

    /// How far from its place the last frame had the thing `key`.
    pub fn drift(&self, key: u64) -> f32 {
        let spot = self.spots.iter().find(|s| s.key == key);
        self.shown.zip(spot).map_or(0.0, |(t, s)| s.shift(t).dx)
    }

    /// How to draw the thing `key`, which belongs at `x`.
    pub fn place(&mut self, key: u64, x: f32, now: Instant) -> Shift {
        let moves = self.settled && crate::anim::enabled();
        let Some(s) = self.spots.iter_mut().find(|s| s.key == key) else {
            let s = Spot {
                key,
                x,
                from: 0.0,
                since: moves.then_some(now),
                born: true,
                seen: true,
            };
            self.spots.push(s);
            return s.shift(now);
        };
        if s.seen {
            // Two things by one name (the same pin twice): they can't share a
            // place, so only the first glides.
            return Shift::NONE;
        }
        s.seen = true;
        if s.x != x {
            let at = s.x + s.shift(now).dx;
            let far = (at - x).abs() >= MIN_MOVE || s.since.is_some();
            s.x = x;
            if moves && far {
                s.from = at - x;
                s.since = Some(now);
                s.born = false;
            }
        }
        s.shift(now)
    }

    /// Call after a frame: forgets things it didn't place. True while
    /// something is still on its way.
    pub fn end_frame(&mut self, now: Instant) -> bool {
        self.settled = true;
        self.shown = Some(now);
        self.spots.retain(|s| s.seen);
        let mut busy = false;
        for s in &mut self.spots {
            s.seen = false;
            if s.passed(now) >= 1.0 {
                s.since = None;
            }
            busy |= s.since.is_some();
        }
        busy
    }
}

impl Spot {
    /// The part of its glide that is over.
    fn passed(&self, now: Instant) -> f32 {
        self.since.map_or(1.0, |t| {
            now.saturating_duration_since(t).as_secs_f32() * 1000.0 / GLIDE_MS as f32
        })
    }

    fn shift(&self, now: Instant) -> Shift {
        let k = Curve::Out.at(self.passed(now));
        if self.born {
            return Shift {
                dx: 0.0,
                scale: BORN_SCALE + (1.0 - BORN_SCALE) * k,
                opacity: k,
            };
        }
        Shift {
            dx: self.from * (1.0 - k),
            ..Shift::NONE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const END: Duration = Duration::from_millis(GLIDE_MS as u64 + 1);

    #[test]
    fn the_first_frame_is_in_place() {
        let (mut g, t) = (Glide::default(), Instant::now());
        assert_eq!(g.place(1, 40.0, t), Shift::NONE);
        assert!(!g.end_frame(t));
    }

    #[test]
    fn a_moved_thing_starts_where_it_was_and_ends_in_place() {
        let (mut g, t) = (Glide::default(), Instant::now());
        g.place(1, 40.0, t);
        g.end_frame(t);
        assert_eq!(g.place(1, 100.0, t).dx, -60.0);
        assert!(g.end_frame(t));
        let mid = g.place(1, 100.0, t + Duration::from_millis(40)).dx;
        assert!(mid > -60.0 && mid < 0.0);
        assert!(g.end_frame(t + Duration::from_millis(40)));
        assert_eq!(g.drift(1), mid, "where the frame had it");
        assert_eq!(g.drift(2), 0.0, "never drawn");
        assert_eq!(g.place(1, 100.0, t + END), Shift::NONE);
        assert!(!g.end_frame(t + END));
        assert_eq!(g.drift(1), 0.0);
    }

    #[test]
    fn a_new_place_midway_does_not_jump() {
        let (mut g, t) = (Glide::default(), Instant::now());
        g.place(1, 0.0, t);
        g.end_frame(t);
        g.place(1, 60.0, t);
        g.end_frame(t);
        let later = t + Duration::from_millis(50);
        let at = 60.0 + g.place(1, 60.0, later).dx;
        g.end_frame(later);
        let turned = 20.0 + g.place(1, 20.0, later).dx;
        assert!((at - turned).abs() < 0.001);
    }

    #[test]
    fn new_things_grow_in_and_gone_ones_are_forgotten() {
        let (mut g, t) = (Glide::default(), Instant::now());
        g.place(1, 0.0, t);
        g.end_frame(t);
        let new = g.place(2, 30.0, t);
        assert_eq!((new.dx, new.opacity), (0.0, 0.0));
        assert!(g.end_frame(t), "2 is growing, 1 is gone");
        g.place(2, 30.0, t + END);
        assert!(!g.end_frame(t + END));
        assert_eq!(g.place(1, 90.0, t + END).opacity, 0.0, "1 is new again");
    }

    #[test]
    fn two_things_by_one_name_do_not_glide_forever() {
        let (mut g, t) = (Glide::default(), Instant::now());
        for i in 0..3 {
            let t = t + END * i;
            assert_eq!(g.place(1, 10.0, t), Shift::NONE);
            assert_eq!(g.place(1, 90.0, t), Shift::NONE);
            assert!(!g.end_frame(t));
        }
    }

    #[test]
    fn small_moves_are_not_worth_a_glide() {
        let (mut g, t) = (Glide::default(), Instant::now());
        g.place(1, 40.0, t);
        g.end_frame(t);
        assert_eq!(g.place(1, 42.0, t), Shift::NONE);
        assert!(!g.end_frame(t));
    }
}
