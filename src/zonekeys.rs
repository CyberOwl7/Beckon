//! Moving a window from zone to zone with the keyboard.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::IsZoomed;

use crate::monitors::Monitor;
use crate::{layout, zoned, zones};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// How far zones may overlap or be apart and still count as side by side.
const SLACK: i32 = 24;

/// `r` turned so that `dir` points to the right: (near edge, far edge) along
/// it, then the two edges across.
pub fn turned(r: &RECT, dir: Dir) -> (i32, i32, i32, i32) {
    match dir {
        Dir::Right => (r.left, r.right, r.top, r.bottom),
        Dir::Left => (-r.right, -r.left, r.top, r.bottom),
        Dir::Down => (r.top, r.bottom, r.left, r.right),
        Dir::Up => (-r.bottom, -r.top, r.left, r.right),
    }
}

/// The zone next to `from` in direction `dir`: the closest one level with it,
/// and of those the one with the longest side in common.
fn neighbour(rects: &[RECT], from: &RECT, dir: Dir) -> Option<usize> {
    let (_, far, lo, hi) = turned(from, dir);
    rects
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let (near, _, a, b) = turned(r, dir);
            let level = b.min(hi) - a.max(lo);
            (near >= far - SLACK && level > 0).then_some((i, near.max(far), -level))
        })
        .min_by_key(|&(_, near, level)| (near, level))
        .map(|(i, ..)| i)
}

/// The zone for a window that is in none, sent in direction `dir`: the first
/// with its middle further that way, or the last one there is.
fn towards(rects: &[RECT], from: &RECT, dir: Dir) -> Option<usize> {
    let middle = |r: &RECT| {
        let (a, b, c, d) = turned(r, dir);
        ((a + b) / 2, (c + d) / 2)
    };
    let (along, across) = middle(from);
    let all = || rects.iter().map(&middle).enumerate();
    all()
        .filter(|(_, (a, _))| *a > along + 8)
        .min_by_key(|&(_, (a, c))| (a, (c - across).abs()))
        .or_else(|| all().min_by_key(|&(_, (a, c))| (-a, (c - across).abs())))
        .map(|(i, _)| i)
}

/// The zones that make up `covered`.
fn inside(rects: &[RECT], covered: &RECT) -> Vec<usize> {
    (0..rects.len())
        .filter(|&i| {
            let r = &rects[i];
            let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            zones::rect_contains(covered, x, y)
        })
        .collect()
}

/// Of the zones `among`, the one furthest in direction `dir`, closest to
/// height `y` (as shares of the screen for another monitor).
fn outermost(rects: &[RECT], among: &[usize], dir: Dir, across: i32) -> Option<usize> {
    among.iter().copied().min_by_key(|&i| {
        let (_, far, a, b) = turned(&rects[i], dir);
        (-far, ((a + b) / 2 - across).abs())
    })
}

/// Where Win+Left/Right takes a window in the zone(s) `covered`, on the same
/// monitor: the next zone, or out of several the last one that way.
fn sideways(rects: &[RECT], covered: &RECT, dir: Dir) -> Option<usize> {
    neighbour(rects, covered, dir).or_else(|| {
        let set = inside(rects, covered);
        let (_, _, a, b) = turned(covered, dir);
        outermost(rects, &set, dir, (a + b) / 2).filter(|_| set.len() > 1)
    })
}

/// The monitor the window is on (all of them, in order, and which).
fn monitor_of(frame: &RECT) -> Option<(Vec<Monitor>, usize)> {
    let mut all = crate::monitors::all();
    all.sort_by_key(|m| (m.rect.left, m.rect.top));
    let (x, y) = (
        (frame.left + frame.right) / 2,
        (frame.top + frame.bottom) / 2,
    );
    let i = all
        .iter()
        .position(|m| zones::rect_contains(&m.rect, x, y))?;
    Some((all, i))
}

/// The zone(s) the window is in: where Beckon put it, or where it happens to be.
fn covered(h: HWND, frame: &RECT, rects: &[RECT]) -> Option<RECT> {
    if unsafe { IsZoomed(h).as_bool() } {
        return None;
    }
    zoned::zone_of(h).or_else(|| rects.iter().find(|r| zoned::near(r, frame, SLACK)).copied())
}

/// Moves the window one zone over, left and right also onto the next monitor
/// past the last zone. False when there is nowhere to go.
pub fn step(h: HWND, dir: Dir) -> bool {
    let frame = layout::visible_frame(h);
    let Some((monitors, mi)) = monitor_of(&frame) else {
        return false;
    };
    let rects = zones::rects_for(&monitors[mi]);
    let vertical = matches!(dir, Dir::Up | Dir::Down);
    let target = match covered(h, &frame, &rects) {
        Some(c) if vertical => neighbour(&rects, &c, dir).map(|i| rects[i]),
        None if vertical => None,
        Some(c) => sideways(&rects, &c, dir).map(|i| rects[i]).or_else(|| {
            let k = mi as i32 + if dir == Dir::Left { -1 } else { 1 };
            let to = monitors.get(usize::try_from(k).ok()?)?;
            // In at the side it left towards, at about the same height.
            let from = &monitors[mi].work;
            let share =
                ((c.top + c.bottom) / 2 - from.top) as f32 / (from.bottom - from.top).max(1) as f32;
            let y = to.work.top + (share * (to.work.bottom - to.work.top) as f32) as i32;
            let other = zones::rects_for(to);
            let back = if dir == Dir::Left {
                Dir::Right
            } else {
                Dir::Left
            };
            let all: Vec<usize> = (0..other.len()).collect();
            outermost(&other, &all, back, y).map(|i| other[i])
        }),
        None => towards(&rects, &frame, dir).map(|i| rects[i]),
    };
    if let Some(t) = target {
        zoned::place(h, t);
    }
    target.is_some()
}

/// The ends of a window over the zones `covered` once it is stretched in
/// direction `dir`. `ends` are those of the last stretch.
fn stretched(
    rects: &[RECT],
    covered: &RECT,
    ends: Option<(usize, usize)>,
    dir: Dir,
) -> Option<(usize, usize)> {
    let known = ends.filter(|&(a, b)| a < rects.len() && b < rects.len());
    let (from, to) = match known {
        Some(e) => e,
        None => {
            let set = inside(rects, covered);
            let along = |i: &usize| turned(&rects[*i], dir);
            (
                *set.iter().min_by_key(|i| along(i).0)?,
                *set.iter().max_by_key(|i| along(i).1)?,
            )
        }
    };
    let next = neighbour(rects, &rects[to], dir)?;
    Some((from, next))
}

/// Stretches the window over the next zone too; back the other way takes that
/// zone off again. One that is in no zone goes into one first.
pub fn extend(h: HWND, dir: Dir) {
    let frame = layout::visible_frame(h);
    let Some((monitors, mi)) = monitor_of(&frame) else {
        return;
    };
    let rects = zones::rects_for(&monitors[mi]);
    let Some(c) = covered(h, &frame, &rects) else {
        if let Some(i) = towards(&rects, &frame, dir) {
            zoned::place(h, rects[i]);
        }
        return;
    };
    if let Some((a, b)) = stretched(&rects, &c, zoned::ends(h), dir) {
        zoned::stretch(h, zones::span(&rects, a, b).1, (a, b));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects(name: &str, gap: i32) -> Vec<RECT> {
        let a = RECT {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 1000,
        };
        zones::preset(name)
            .unwrap()
            .into_iter()
            .map(|f| zones::zone_rect(a, f, gap))
            .collect()
    }

    #[test]
    fn arrows_go_to_the_zone_that_way() {
        for gap in [0, 16] {
            let g = rects("grid", gap); // 0 1 / 2 3
            assert_eq!(sideways(&g, &g[0], Dir::Right), Some(1));
            assert_eq!(sideways(&g, &g[2], Dir::Right), Some(3));
            assert_eq!(sideways(&g, &g[3], Dir::Right), None);
            assert_eq!(neighbour(&g, &g[1], Dir::Down), Some(3));
            assert_eq!(neighbour(&g, &g[3], Dir::Up), Some(1));
            assert_eq!(neighbour(&g, &g[1], Dir::Up), None);
            // Columns have nothing above or below.
            let c = rects("columns-3", gap);
            assert_eq!(neighbour(&c, &c[1], Dir::Up), None);
            assert_eq!(neighbour(&c, &c[1], Dir::Left), Some(0));
        }
    }

    #[test]
    fn out_of_several_zones_to_the_last_one() {
        let c = rects("columns-3", 0);
        let two = zones::union(&c[0], &c[1]);
        assert_eq!(sideways(&c, &two, Dir::Right), Some(2));
        assert_eq!(sideways(&c, &two, Dir::Left), Some(0));
        let all = zones::union(&c[0], &c[2]);
        assert_eq!(sideways(&c, &all, Dir::Right), Some(2));
    }

    #[test]
    fn a_loose_window_goes_to_the_nearest_zone() {
        let c = rects("columns-4", 0);
        let at = |l, r| RECT {
            left: l,
            top: 200,
            right: r,
            bottom: 700,
        };
        assert_eq!(towards(&c, &at(100, 500), Dir::Right), Some(1));
        assert_eq!(towards(&c, &at(400, 800), Dir::Right), Some(2));
        assert_eq!(towards(&c, &at(400, 800), Dir::Left), Some(1));
        // Further out than any zone's middle: the outer one.
        assert_eq!(towards(&c, &at(0, 200), Dir::Left), Some(0));
    }

    #[test]
    fn stretching_grows_and_shrinks() {
        let c = rects("columns-4", 0);
        let mut ends = stretched(&c, &c[1], None, Dir::Right);
        assert_eq!(ends, Some((1, 2)));
        ends = stretched(&c, &zones::union(&c[1], &c[2]), ends, Dir::Right);
        assert_eq!(ends, Some((1, 3)));
        ends = stretched(&c, &zones::union(&c[1], &c[3]), ends, Dir::Left);
        assert_eq!(ends, Some((1, 2)));
        ends = stretched(&c, &zones::union(&c[1], &c[2]), ends, Dir::Left);
        assert_eq!(ends, Some((1, 1)));
        // On past where it started.
        ends = stretched(&c, &c[1], ends, Dir::Left);
        assert_eq!(ends, Some((1, 0)));
        // Covering two zones already, by dragging: from the end that way.
        let two = zones::union(&c[1], &c[2]);
        assert_eq!(stretched(&c, &two, None, Dir::Right), Some((1, 3)));
        assert_eq!(stretched(&c, &two, None, Dir::Left), Some((2, 0)));
        assert_eq!(stretched(&c, &c[3], None, Dir::Right), None);
    }
}
