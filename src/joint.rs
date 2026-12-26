//! Resizing windows in zones together: while the user drags the edge of one,
//! the windows on the other side of that edge follow it.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

use crate::zonekeys::{turned, Dir};
use crate::{layout, zoned, zones};

const SIDES: [Dir; 4] = [Dir::Left, Dir::Right, Dir::Up, Dir::Down];
/// No window is squeezed below this, in pixels.
const SMALLEST: i32 = 160;
/// How far from the edge (besides the gap) a window may be and still touch it.
const SLACK: i32 = 16;

/// Whether the window lies across the edge that moves, or on the same side of
/// it as the window being resized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Across,
    Beside,
}

/// The windows that move with the edge of `frames[me]` on side `dir`: those
/// across from it, those beside it that share these, and so on.
fn along(frames: &[RECT], me: usize, dir: Dir, reach: i32) -> Vec<(usize, Part)> {
    let line = turned(&frames[me], dir).1;
    let mut found = vec![(me, Part::Beside)];
    let mut next = 0;
    while let Some(&(from, part)) = found.get(next) {
        next += 1;
        let (_, _, lo, hi) = turned(&frames[from], dir);
        for (i, r) in frames.iter().enumerate() {
            let (near, far, a, b) = turned(r, dir);
            let (edge, other) = match part {
                Part::Beside => (near, Part::Across),
                Part::Across => (far, Part::Beside),
            };
            let touches = (edge - line).abs() <= reach && b.min(hi) - a.max(lo) > SLACK;
            if touches && !found.iter().any(|(f, _)| *f == i) {
                found.push((i, other));
            }
        }
    }
    found.remove(0);
    found
}

/// `r` after the edge on side `dir` moved by `by` (outwards from the window
/// being resized).
fn moved(r: RECT, part: Part, dir: Dir, by: i32) -> RECT {
    let (near, far, lo, hi) = turned(&r, dir);
    let (near, far) = match part {
        Part::Across => (near + by.min((far - near - SMALLEST).max(0)), far),
        Part::Beside => (near, far + by.max(-(far - near - SMALLEST).max(0))),
    };
    match dir {
        Dir::Right => RECT {
            left: near,
            right: far,
            top: lo,
            bottom: hi,
        },
        Dir::Left => RECT {
            left: -far,
            right: -near,
            top: lo,
            bottom: hi,
        },
        Dir::Down => RECT {
            top: near,
            bottom: far,
            left: lo,
            right: hi,
        },
        Dir::Up => RECT {
            top: -far,
            bottom: -near,
            left: lo,
            right: hi,
        },
    }
}

struct Follower {
    hwnd: HWND,
    /// Its visible frame and its outer rectangle at the start.
    frame: RECT,
    outer: RECT,
    sides: Vec<(Dir, Part)>,
    /// The frame it was last asked to take, and when.
    sent: (RECT, Instant),
}

pub struct Joint {
    hwnd: HWND,
    start: RECT,
    followers: Vec<Follower>,
}

impl Joint {
    /// The user takes hold of a border of `hwnd`. None if it is not in a zone
    /// or has no neighbours in theirs.
    pub fn start(hwnd: HWND) -> Option<Joint> {
        let windows = zoned::in_place();
        let me = windows.iter().position(|h| *h == hwnd)?;
        let frames: Vec<RECT> = windows.iter().map(|h| layout::visible_frame(*h)).collect();
        let reach = zones::gap().min(64) as i32 + SLACK;
        let mut followers: Vec<Follower> = Vec::new();
        for dir in SIDES {
            for (i, part) in along(&frames, me, dir, reach) {
                if let Some(f) = followers.iter_mut().find(|f| f.hwnd == windows[i]) {
                    f.sides.push((dir, part));
                    continue;
                }
                let mut outer = RECT::default();
                if unsafe { GetWindowRect(windows[i], &mut outer) }.is_err() {
                    continue;
                }
                followers.push(Follower {
                    hwnd: windows[i],
                    frame: frames[i],
                    outer,
                    sides: vec![(dir, part)],
                    sent: (frames[i], Instant::now()),
                });
            }
        }
        (!followers.is_empty()).then_some(Joint {
            hwnd,
            start: frames[me],
            followers,
        })
    }

    pub fn windows(&self) -> impl Iterator<Item = HWND> + '_ {
        self.followers.iter().map(|f| f.hwnd)
    }

    /// Brings the neighbours to where the edge is now. A slow one is asked
    /// again only once it got where it was last asked to, or after a while,
    /// except for the `last` time.
    pub fn follow(&mut self, last: bool) {
        let now = layout::visible_frame(self.hwnd);
        let start = self.start;
        for f in &mut self.followers {
            let mut to = f.frame;
            for &(dir, part) in &f.sides {
                let by = turned(&now, dir).1 - turned(&start, dir).1;
                to = moved(to, part, dir, by);
            }
            let (sent, at) = f.sent;
            if to == sent {
                continue;
            }
            let there = zoned::near(&layout::visible_frame(f.hwnd), &sent, 2);
            if !(last || there || at.elapsed() > Duration::from_millis(150)) {
                continue;
            }
            f.sent = (to, Instant::now());
            // Its invisible borders are around it as before.
            layout::move_outer(
                f.hwnd,
                RECT {
                    left: to.left + f.outer.left - f.frame.left,
                    top: to.top + f.outer.top - f.frame.top,
                    right: to.right + f.outer.right - f.frame.right,
                    bottom: to.bottom + f.outer.bottom - f.frame.bottom,
                },
            );
        }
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
    fn the_windows_along_an_edge_move_with_it() {
        for gap in [0, 8] {
            let c = rects("columns-3", gap);
            let reach = gap + SLACK;
            assert_eq!(along(&c, 0, Dir::Right, reach), vec![(1, Part::Across)]);
            assert_eq!(along(&c, 1, Dir::Left, reach), vec![(0, Part::Across)]);
            assert_eq!(along(&c, 0, Dir::Left, reach), vec![]);
            // Left column of two next to a full-height center: the one below
            // shares the center's edge, so it comes along.
            let p = rects("priority-grid", gap);
            assert_eq!(
                along(&p, 0, Dir::Right, reach),
                vec![(2, Part::Across), (1, Part::Beside)]
            );
            // In a grid the other row is on its own.
            let g = rects("grid", gap);
            assert_eq!(along(&g, 0, Dir::Right, reach), vec![(1, Part::Across)]);
        }
    }

    #[test]
    fn edges_move_and_nothing_gets_too_small() {
        let c = rects("columns-3", 0); // 400 wide each
        let r = moved(c[1], Part::Across, Dir::Right, 100);
        assert_eq!((r.left, r.right), (500, 800));
        let r = moved(c[1], Part::Across, Dir::Left, 100);
        assert_eq!((r.left, r.right), (400, 700));
        let r = moved(c[1], Part::Beside, Dir::Right, -100);
        assert_eq!((r.left, r.right), (400, 700));
        let r = moved(c[1], Part::Across, Dir::Right, 390);
        assert_eq!(r.right - r.left, SMALLEST);
        let r = moved(c[1], Part::Across, Dir::Down, 100);
        assert_eq!((r.top, r.bottom, r.left), (100, 1000, 400));
    }

    #[test]
    #[ignore = "opens windows"]
    fn a_neighbour_follows_and_stays_in_its_zone() {
        use crate::zoned::test_window::{close, open, rect};
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
        zones::set_gap(0);
        let (a, b) = (
            open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250)),
            open(WS_OVERLAPPEDWINDOW, rect(50, 50, 350, 250)),
        );
        zoned::place(a, rect(0, 0, 500, 600));
        assert!(Joint::start(a).is_none());
        zoned::place(b, rect(500, 0, 1000, 600));
        let mut j = Joint::start(a).unwrap();
        layout::move_outer(a, rect(0, 0, 650, 600));
        j.follow(false);
        assert_eq!(layout::visible_frame(b), rect(650, 0, 1000, 600));
        // Esc: the window is back, and so is the neighbour.
        layout::move_outer(a, rect(0, 0, 500, 600));
        j.follow(true);
        assert_eq!(layout::visible_frame(b), rect(500, 0, 1000, 600));
        layout::move_outer(a, rect(0, 0, 300, 600));
        j.follow(true);
        zoned::resized(&[a, b]);
        assert_eq!(zoned::in_place().len(), 2);
        // Once more, from where they are now.
        let mut j = Joint::start(b).unwrap();
        layout::move_outer(b, rect(400, 0, 1000, 600));
        j.follow(true);
        assert_eq!(layout::visible_frame(a), rect(0, 0, 400, 600));
        close(a);
        close(b);
    }
}
