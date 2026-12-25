//! Tells a pointer on its way to a panel from one that only passes by, so a
//! window preview or a submenu isn't swapped for another one while the pointer
//! crosses other buttons or rows to get there.

use std::collections::VecDeque;

use windows::Win32::Foundation::{POINT, RECT};

/// A direction is read from where the pointer was this long ago.
const LOOK_BACK_MS: u64 = 100;
/// Moves shorter than this have no direction (pixels).
const MIN_MOVE: i32 = 4;
/// How steeply the pointer has to go for the panel, against how fast it goes
/// along it. Below that it follows the bar, or the list, a little unevenly.
const MIN_SLOPE: f32 = 0.25;

/// Where the pointer has been in the last moment (screen pixels).
#[derive(Default)]
pub struct Aim {
    trail: VecDeque<(POINT, u64)>,
}

impl Aim {
    /// The pointer is at `at`. False if it already was.
    pub fn moved(&mut self, at: POINT, now: u64) -> bool {
        if self.trail.back().is_some_and(|(p, _)| *p == at) {
            return false;
        }
        self.trail.push_back((at, now));
        // One older point stays: that is where it was back then.
        while self
            .trail
            .get(1)
            .is_some_and(|(_, t)| now.saturating_sub(*t) >= LOOK_BACK_MS)
        {
            self.trail.pop_front();
        }
        true
    }

    /// Whether the pointer, now at `at`, is on its way to `panel`.
    pub fn heads_for(&self, panel: &RECT, at: POINT, now: u64) -> bool {
        let old = |t: u64| now.saturating_sub(t) >= LOOK_BACK_MS;
        let from = self.trail.iter().rev().find(|(_, t)| old(*t));
        from.or(self.trail.front())
            .is_some_and(|(from, _)| towards(*from, at, panel))
    }
}

/// Whether a straight line from `from` through `at` goes on to `panel`.
fn towards(from: POINT, at: POINT, panel: &RECT) -> bool {
    let (dx, dy) = ((at.x - from.x) as f32, (at.y - from.y) as f32);
    if dx.abs().max(dy.abs()) < MIN_MOVE as f32 {
        return false;
    }
    // How far the panel is away on either axis: 0 when level with it.
    let gap = |at: i32, lo: i32, hi: i32| {
        if at < lo {
            (lo - at) as f32
        } else if at >= hi {
            (hi - 1 - at) as f32
        } else {
            0.0
        }
    };
    let gx = gap(at.x, panel.left, panel.right);
    let gy = gap(at.y, panel.top, panel.bottom);
    if gx == 0.0 && gy == 0.0 {
        return true; // on it
    }
    let lands = |steps: f32, at: i32, d: f32, lo: i32, hi: i32| {
        let end = at as f32 + d * steps;
        end >= lo as f32 && end < hi as f32
    };
    // Reaching its upper or lower edge, or its left or right one.
    let over = gy * dy > 0.0
        && dy.abs() >= dx.abs() * MIN_SLOPE
        && lands(gy / dy, at.x, dx, panel.left, panel.right);
    let beside = gx * dx > 0.0
        && dx.abs() >= dy.abs() * MIN_SLOPE
        && lands(gx / dx, at.y, dy, panel.top, panel.bottom);
    over || beside
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    /// A preview above a bar whose buttons are at y 1010 or so.
    const PREVIEW: RECT = RECT {
        left: 500,
        top: 760,
        right: 780,
        bottom: 980,
    };
    /// A submenu to the right of a menu's rows.
    const SUBMENU: RECT = RECT {
        left: 400,
        top: 100,
        right: 600,
        bottom: 400,
    };

    #[test]
    fn a_slanted_move_to_the_preview_counts() {
        assert!(towards(pt(560, 1020), pt(590, 1005), &PREVIEW));
        assert!(towards(pt(800, 1020), pt(780, 1005), &PREVIEW));
        assert!(towards(pt(640, 1020), pt(640, 1010), &PREVIEW));
    }

    #[test]
    fn moving_along_the_bar_does_not() {
        assert!(!towards(pt(560, 1010), pt(600, 1010), &PREVIEW));
        // Not quite level, as hands are.
        assert!(!towards(pt(560, 1012), pt(600, 1006), &PREVIEW));
        // Away from it, and past its side.
        assert!(!towards(pt(560, 1000), pt(590, 1020), &PREVIEW));
        assert!(!towards(pt(800, 1020), pt(830, 1000), &PREVIEW));
        // A pointer that rests has no direction.
        assert!(!towards(pt(560, 1010), pt(561, 1008), &PREVIEW));
    }

    #[test]
    fn a_submenu_is_reached_sideways() {
        assert!(towards(pt(250, 120), pt(280, 150), &SUBMENU));
        // Down the list, drifting a little.
        assert!(!towards(pt(250, 120), pt(254, 160), &SUBMENU));
        // Below its end by the time it gets there.
        assert!(!towards(pt(250, 330), pt(280, 370), &SUBMENU));
    }

    #[test]
    fn the_direction_is_that_of_the_last_moment() {
        let mut aim = Aim::default();
        assert!(!aim.heads_for(&PREVIEW, pt(560, 1020), 1000));
        assert!(aim.moved(pt(560, 1020), 1000));
        assert!(!aim.moved(pt(560, 1020), 1010));
        // It rested, then went for the preview.
        aim.moved(pt(575, 1012), 5000);
        assert!(aim.heads_for(&PREVIEW, pt(590, 1004), 5020));
        aim.moved(pt(590, 1004), 5020);
        // Then along the bar for longer than the look back.
        aim.moved(pt(620, 1004), 5080);
        aim.moved(pt(650, 1004), 5130);
        assert!(!aim.heads_for(&PREVIEW, pt(680, 1004), 5200));
        // Resting now: no longer on its way.
        assert!(!aim.heads_for(&PREVIEW, pt(650, 1004), 9000));
    }
}
