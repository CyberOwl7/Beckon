//! Zone layouts: named sets of rectangles (fractions of a monitor's work area),
//! presets, the per-monitor assignment kept in `%APPDATA%\Beckon\zones.toml`,
//! and the geometry used by the overlay, the editor and the menu.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::RECT;

use crate::layout::Frac;
use crate::monitors::Monitor;

const EPS: f32 = 0.002;
/// Smallest zone side as a fraction of the monitor.
pub const MIN_SIDE: f32 = 0.05;

/// Built-in layouts, in the order the editor's number keys use.
pub const PRESETS: [(&str, &str); 7] = [
    ("columns-2", "Two columns"),
    ("columns-3", "Three columns"),
    ("columns-4", "Four columns"),
    ("wide-center", "Wide center"),
    ("grid", "Grid"),
    ("priority-grid", "Priority grid"),
    ("rows-2", "Two rows"),
];

pub fn preset(name: &str) -> Option<Vec<Frac>> {
    let cols = |n: usize| {
        (0..n)
            .map(|i| Frac(i as f32 / n as f32, 0.0, 1.0 / n as f32, 1.0))
            .collect::<Vec<_>>()
    };
    Some(match name {
        "columns-2" => cols(2),
        "columns-3" => cols(3),
        "columns-4" => cols(4),
        "wide-center" => vec![
            Frac(0.0, 0.0, 0.25, 1.0),
            Frac(0.25, 0.0, 0.5, 1.0),
            Frac(0.75, 0.0, 0.25, 1.0),
        ],
        "grid" => vec![
            Frac(0.0, 0.0, 0.5, 0.5),
            Frac(0.5, 0.0, 0.5, 0.5),
            Frac(0.0, 0.5, 0.5, 0.5),
            Frac(0.5, 0.5, 0.5, 0.5),
        ],
        "priority-grid" => vec![
            Frac(0.0, 0.0, 0.25, 0.5),
            Frac(0.0, 0.5, 0.25, 0.5),
            Frac(0.25, 0.0, 0.5, 1.0),
            Frac(0.75, 0.0, 0.25, 0.5),
            Frac(0.75, 0.5, 0.25, 0.5),
        ],
        "rows-2" => vec![Frac(0.0, 0.0, 1.0, 0.5), Frac(0.0, 0.5, 1.0, 0.5)],
        _ => return None,
    })
}

/// A layout as stored in zones.toml: zones as [x, y, w, h] in percent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredLayout {
    pub name: String,
    pub zones: Vec<[f32; 4]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Store {
    /// Monitor number ("1", "2", …) to layout name. Missing means "auto".
    pub monitors: BTreeMap<String, String>,
    /// Custom layouts made in the editor (or by hand).
    pub layouts: Vec<StoredLayout>,
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::default());
    /// The gap between zones from the settings, in pixels.
    static GAP: std::cell::Cell<u32> = const { std::cell::Cell::new(8) };
}

/// The gap between zones (from the settings in use).
pub fn gap() -> u32 {
    GAP.with(|g| g.get())
}

pub fn set_gap(px: u32) {
    GAP.with(|g| g.set(px));
}

fn file() -> std::path::PathBuf {
    crate::paths::config_dir().join("zones.toml")
}

/// Reads zones.toml. A broken file is logged and the previous settings stay.
pub fn load() {
    let path = file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    match toml::from_str::<Store>(&text) {
        Ok(s) => STORE.with(|st| *st.borrow_mut() = s),
        Err(e) => tracing::error!("zones.toml not applied: {e}"),
    }
}

fn save(store: &Store) {
    let header = "# Beckon zone layouts. Written by the zone editor (Alt+Shift+Z); safe to edit.\n\
                  # [monitors] maps a monitor number to a layout: a preset (columns-2, columns-3,\n\
                  # columns-4, wide-center, grid, priority-grid, rows-2), \"auto\", or a custom layout\n\
                  # below. Zones are [x, y, width, height] in percent of the monitor.\n\n";
    crate::util::save_toml(&file(), header, store);
}

fn to_frac(z: &[f32; 4]) -> Frac {
    Frac(z[0] / 100.0, z[1] / 100.0, z[2] / 100.0, z[3] / 100.0)
}

fn to_percent(f: &Frac) -> [f32; 4] {
    let r = |v: f32| (v * 10000.0).round() / 100.0;
    [r(f.0), r(f.1), r(f.2), r(f.3)]
}

/// The layout used when a monitor has none set: wide screens get a wide center column.
fn auto_layout(m: &Monitor) -> &'static str {
    let w = (m.work.right - m.work.left) as f32;
    let h = (m.work.bottom - m.work.top).max(1) as f32;
    if w / h >= 2.0 {
        "wide-center"
    } else {
        "columns-2"
    }
}

/// Name of the layout assigned to a monitor.
pub fn layout_name(m: &Monitor) -> String {
    STORE.with(|s| {
        s.borrow()
            .monitors
            .get(&m.number.to_string())
            .filter(|n| n.as_str() != "auto")
            .cloned()
            .unwrap_or_else(|| auto_layout(m).to_string())
    })
}

/// The zones of a monitor as fractions of its work area.
pub fn layout_for(m: &Monitor) -> Vec<Frac> {
    let name = layout_name(m);
    let custom = STORE.with(|s| {
        s.borrow()
            .layouts
            .iter()
            .find(|l| l.name == name)
            .map(|l| l.zones.iter().map(to_frac).collect::<Vec<_>>())
    });
    custom
        .filter(|z| !z.is_empty())
        .or_else(|| preset(&name))
        .unwrap_or_else(|| preset(auto_layout(m)).unwrap_or_default())
}

/// The zones windows are put in on monitor `m`, in pixels: its layout, or its
/// two halves when that has only one zone.
pub fn rects_for(m: &Monitor) -> Vec<RECT> {
    let mut fracs = layout_for(m);
    if fracs.len() < 2 {
        fracs = vec![Frac(0.0, 0.0, 0.5, 1.0), Frac(0.5, 0.0, 0.5, 1.0)];
    }
    let gap = gap().min(64) as i32;
    fracs.iter().map(|f| zone_rect(m.work, *f, gap)).collect()
}

/// Saves `zones` as the custom layout of monitor `m` and assigns it.
pub fn save_custom(m: &Monitor, zones: &[Frac]) {
    let name = format!("custom-{}", m.number);
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        let stored = StoredLayout {
            name: name.clone(),
            zones: zones.iter().map(to_percent).collect(),
        };
        if let Some(l) = s.layouts.iter_mut().find(|l| l.name == name) {
            *l = stored;
        } else {
            s.layouts.push(stored);
        }
        s.monitors.insert(m.number.to_string(), name);
        save(&s);
    });
}

/// Assigns a preset to monitor `m`.
pub fn assign_preset(m: &Monitor, name: &str) {
    STORE.with(|s| {
        let mut s = s.borrow_mut();
        s.monitors.insert(m.number.to_string(), name.to_string());
        save(&s);
    });
}

// ---------- Geometry ----------

/// Pixel rectangle of a zone inside `area`, with `gap` pixels between zones and
/// around the edge (half a gap on each side of an inner edge).
pub fn zone_rect(area: RECT, f: Frac, gap: i32) -> RECT {
    let aw = (area.right - area.left) as f32;
    let ah = (area.bottom - area.top) as f32;
    let g = gap as f32;
    let inset = |at_edge: bool| if at_edge { g } else { g / 2.0 };
    let l = area.left as f32 + f.0 * aw + inset(f.0 < EPS);
    let t = area.top as f32 + f.1 * ah + inset(f.1 < EPS);
    let r = area.left as f32 + (f.0 + f.2) * aw - inset(f.0 + f.2 > 1.0 - EPS);
    let b = area.top as f32 + (f.1 + f.3) * ah - inset(f.1 + f.3 > 1.0 - EPS);
    RECT {
        left: l.round() as i32,
        top: t.round() as i32,
        right: (r.round() as i32).max(l.round() as i32 + 1),
        bottom: (b.round() as i32).max(t.round() as i32 + 1),
    }
}

pub fn rect_contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

pub fn union(a: &RECT, b: &RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// Zone under a point; points in a gap go to the nearest zone.
pub fn zone_at(rects: &[RECT], x: i32, y: i32) -> Option<usize> {
    if let Some(i) = rects.iter().position(|r| rect_contains(r, x, y)) {
        return Some(i);
    }
    let dist = |r: &RECT| {
        let dx = (r.left - x).max(0).max(x - r.right);
        let dy = (r.top - y).max(0).max(y - r.bottom);
        dx * dx + dy * dy
    };
    rects
        .iter()
        .enumerate()
        .min_by_key(|(_, r)| dist(r))
        .filter(|(_, r)| dist(r) < 64 * 64)
        .map(|(i, _)| i)
}

/// How much of `a` lies in `b`, 0 to 1.
fn share_in(a: &RECT, b: &RECT) -> f32 {
    let area = |r: &RECT| (r.right - r.left).max(0) as f32 * (r.bottom - r.top).max(0) as f32;
    let both = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    if both.left >= both.right || both.top >= both.bottom {
        return 0.0;
    }
    area(&both) / area(a).max(1.0)
}

/// Where a window that covered `was` belongs among `rects`, after the zones
/// changed: over all zones that lie mostly in it, else in the one most like it.
pub fn closest(rects: &[RECT], was: &RECT) -> Option<RECT> {
    let inside: Vec<usize> = (0..rects.len())
        .filter(|&i| share_in(&rects[i], was) > 0.6)
        .collect();
    if let Some((_, r)) = span_all(rects, &inside) {
        return Some(r);
    }
    let alike = |r: &RECT| share_in(r, was) * share_in(was, r);
    rects
        .iter()
        .max_by(|a, b| alike(a).total_cmp(&alike(b)))
        .copied()
}

/// The zones pointed at: the one under the point, or near a line between
/// zones (within `reach` pixels) all that meet there.
pub fn zones_at(rects: &[RECT], x: i32, y: i32, reach: i32) -> Vec<usize> {
    let Some(first) = zone_at(rects, x, y) else {
        return Vec::new();
    };
    let near = |r: &RECT| {
        x >= r.left - reach && x < r.right + reach && y >= r.top - reach && y < r.bottom + reach
    };
    (0..rects.len())
        // Overlapping zones have no line between them: the first one counts.
        .filter(|&i| i == first || (near(&rects[i]) && !intersects(&rects[i], &rects[first])))
        .collect()
}

/// `span` over any number of zones; nothing for none.
pub fn span_all(rects: &[RECT], of: &[usize]) -> Option<(Vec<usize>, RECT)> {
    let (first, rest) = of.split_first()?;
    let start = (vec![*first], rects[*first]);
    if rest.is_empty() {
        return Some(start);
    }
    let mut bounds = start.1;
    for &i in rest {
        bounds = union(&bounds, &rects[i]);
    }
    Some(grow(rects, bounds))
}

/// Zones covered when spanning from zone `a` to zone `b`: every zone that
/// touches their bounding box. Returns the indexes and the bounding rect.
pub fn span(rects: &[RECT], a: usize, b: usize) -> (Vec<usize>, RECT) {
    grow(rects, union(&rects[a], &rects[b]))
}

/// Every zone that touches `bounds`, and the rectangle around them.
fn grow(rects: &[RECT], mut bounds: RECT) -> (Vec<usize>, RECT) {
    // Grow until stable, so the result is a clean rectangle of whole zones.
    loop {
        let mut grown = bounds;
        for r in rects.iter().filter(|r| intersects(r, &bounds)) {
            grown = union(&grown, r);
        }
        if grown == bounds {
            break;
        }
        bounds = grown;
    }
    let set = (0..rects.len())
        .filter(|i| intersects(&rects[*i], &bounds))
        .collect();
    (set, bounds)
}

// ---------- Editing ----------

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < EPS
}

/// Splits zone `i` at fraction `at` (absolute), vertically or horizontally.
pub fn split(zones: &mut Vec<Frac>, i: usize, at: f32, vertical: bool) -> bool {
    let Some(z) = zones.get(i).copied() else {
        return false;
    };
    if vertical {
        let left = at - z.0;
        if left < MIN_SIDE || z.2 - left < MIN_SIDE {
            return false;
        }
        zones[i] = Frac(z.0, z.1, left, z.3);
        zones.insert(i + 1, Frac(at, z.1, z.2 - left, z.3));
    } else {
        let top = at - z.1;
        if top < MIN_SIDE || z.3 - top < MIN_SIDE {
            return false;
        }
        zones[i] = Frac(z.0, z.1, z.2, top);
        zones.insert(i + 1, Frac(z.0, at, z.2, z.3 - top));
    }
    true
}

/// An inner divider: the line at `pos` (x when `vertical`), between `from` and `to`
/// along the line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Divider {
    pub vertical: bool,
    pub pos: f32,
    pub from: f32,
    pub to: f32,
}

/// Edges of zone `z` along the given axis: (low edge, high edge, perpendicular range).
fn edges(z: &Frac, vertical: bool) -> (f32, f32, f32, f32) {
    if vertical {
        (z.0, z.0 + z.2, z.1, z.1 + z.3)
    } else {
        (z.1, z.1 + z.3, z.0, z.0 + z.2)
    }
}

/// The connected divider through point (x, y) within `tol`, if any. Dividers at
/// the monitor edge do not count.
pub fn divider_at(zones: &[Frac], x: f32, y: f32, tol_x: f32, tol_y: f32) -> Option<Divider> {
    for vertical in [true, false] {
        let (p, q, tol) = if vertical {
            (x, y, tol_x)
        } else {
            (y, x, tol_y)
        };
        for z in zones {
            let (lo, hi, a, b) = edges(z, vertical);
            for e in [lo, hi] {
                if !(EPS..=1.0 - EPS).contains(&e) || (p - e).abs() > tol || q < a || q > b {
                    continue;
                }
                let (from, to) = connected_extent(zones, vertical, e, a, b);
                return Some(Divider {
                    vertical,
                    pos: e,
                    from,
                    to,
                });
            }
        }
    }
    None
}

/// Grows the range [a, b] along the line at `e` to every zone edge on that line
/// that touches it.
fn connected_extent(zones: &[Frac], vertical: bool, e: f32, mut a: f32, mut b: f32) -> (f32, f32) {
    loop {
        let mut changed = false;
        for z in zones {
            let (lo, hi, za, zb) = edges(z, vertical);
            if (near(lo, e) || near(hi, e)) && za <= b + EPS && zb >= a - EPS {
                if za < a - EPS {
                    a = za;
                    changed = true;
                }
                if zb > b + EPS {
                    b = zb;
                    changed = true;
                }
            }
        }
        if !changed {
            return (a, b);
        }
    }
}

/// Moves a divider to `to`, resizing the zones on both sides. Stops short of
/// making any zone smaller than MIN_SIDE. Returns the divider's new position.
pub fn move_divider(zones: &mut [Frac], d: Divider, to: f32) -> f32 {
    let on_line = |z: &Frac| {
        let (_, _, a, b) = edges(z, d.vertical);
        a >= d.from - EPS && b <= d.to + EPS
    };
    // Limits from the zones touching the line.
    let (mut min, mut max) = (0.0f32, 1.0f32);
    for z in zones.iter().filter(|z| on_line(z)) {
        let (lo, hi, _, _) = edges(z, d.vertical);
        if near(hi, d.pos) {
            min = min.max(lo + MIN_SIDE);
        }
        if near(lo, d.pos) {
            max = max.min(hi - MIN_SIDE);
        }
    }
    if min > max {
        return d.pos;
    }
    let to = to.clamp(min, max);
    for z in zones.iter_mut().filter(|z| on_line(z)) {
        let (lo, hi, _, _) = edges(z, d.vertical);
        let (start, len) = if d.vertical {
            (&mut z.0, &mut z.2)
        } else {
            (&mut z.1, &mut z.3)
        };
        if near(hi, d.pos) {
            *len = to - lo;
        } else if near(lo, d.pos) {
            *start = to;
            *len = hi - to;
        }
    }
    to
}

/// Removes a divider by merging the two zones on either side of it, when they
/// line up exactly. Returns false if the divider does not separate exactly two
/// matching zones.
pub fn merge_at(zones: &mut Vec<Frac>, d: Divider) -> bool {
    let touching: Vec<usize> = (0..zones.len())
        .filter(|i| {
            let (lo, hi, a, b) = edges(&zones[*i], d.vertical);
            (near(lo, d.pos) || near(hi, d.pos)) && a >= d.from - EPS && b <= d.to + EPS
        })
        .collect();
    // Find a pair across the line with the same perpendicular range.
    for &i in &touching {
        for &j in &touching {
            let (ilo, ihi, ia, ib) = edges(&zones[i], d.vertical);
            let (jlo, _, ja, jb) = edges(&zones[j], d.vertical);
            if i != j && near(ihi, d.pos) && near(jlo, d.pos) && near(ia, ja) && near(ib, jb) {
                let (_, jhi, _, _) = edges(&zones[j], d.vertical);
                let merged = if d.vertical {
                    Frac(ilo, ia, jhi - ilo, ib - ia)
                } else {
                    Frac(ia, ilo, ib - ia, jhi - ilo)
                };
                let _ = ihi;
                zones[i] = merged;
                zones.remove(j);
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> f32 {
        1.0
    }

    #[test]
    fn presets_cover_the_screen() {
        for (name, _) in PRESETS {
            let z = preset(name).unwrap();
            let total: f32 = z.iter().map(|f| f.2 * f.3).sum();
            assert!((total - area()).abs() < 1e-4, "{name} covers {total}");
        }
    }

    #[test]
    fn zone_rects_have_gaps() {
        let a = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 500,
        };
        let l = zone_rect(a, Frac(0.0, 0.0, 0.5, 1.0), 8);
        let r = zone_rect(a, Frac(0.5, 0.0, 0.5, 1.0), 8);
        assert_eq!((l.left, l.top, l.right, l.bottom), (8, 8, 496, 492));
        assert_eq!(r.left - l.right, 8);
        assert_eq!(r.right, 992);
    }

    #[test]
    fn span_grows_to_whole_zones() {
        let a = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        };
        let rects: Vec<RECT> = preset("priority-grid")
            .unwrap()
            .into_iter()
            .map(|f| zone_rect(a, f, 0))
            .collect();
        // Top-left to center: the bounding box touches the bottom-left zone too.
        let (set, b) = span(&rects, 0, 2);
        assert_eq!(set, vec![0, 1, 2]);
        assert_eq!((b.left, b.top, b.right, b.bottom), (0, 0, 750, 1000));
    }

    #[test]
    fn the_line_between_zones_covers_both() {
        let a = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 1000,
        };
        let rects = |name: &str, gap: i32| -> Vec<RECT> {
            preset(name)
                .unwrap()
                .into_iter()
                .map(|f| zone_rect(a, f, gap))
                .collect()
        };
        for gap in [0, 8] {
            let grid = rects("grid", gap);
            assert_eq!(zones_at(&grid, 200, 200, 24), vec![0]);
            assert_eq!(zones_at(&grid, 490, 200, 24), vec![0, 1]);
            assert_eq!(zones_at(&grid, 505, 495, 24), vec![0, 1, 2, 3]);
            // The screen's own edge is not a line between zones.
            assert_eq!(zones_at(&grid, 2, 200, 24), vec![0]);
        }
        let pg = rects("priority-grid", 0);
        let at = zones_at(&pg, 255, 200, 24);
        assert_eq!(at, vec![0, 2]);
        // A whole rectangle of zones: the one below the first comes along.
        assert_eq!(span_all(&pg, &at).unwrap().0, vec![0, 1, 2]);
        assert!(span_all(&pg, &[]).is_none());
    }

    #[test]
    fn windows_find_their_zone_after_a_change() {
        let a = RECT {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 1000,
        };
        let rects = |z: &[Frac]| -> Vec<RECT> { z.iter().map(|f| zone_rect(a, *f, 0)).collect() };
        let of = |name: &str| rects(&preset(name).unwrap());
        // The same place under a new line.
        let halves = of("columns-2");
        let uneven = rects(&[Frac(0.0, 0.0, 0.3, 1.0), Frac(0.3, 0.0, 0.7, 1.0)]);
        assert_eq!(closest(&uneven, &halves[0]), Some(uneven[0]));
        assert_eq!(closest(&uneven, &halves[1]), Some(uneven[1]));
        // Three columns and back: each window to its own.
        let (wide, thirds) = (of("wide-center"), of("columns-3"));
        for i in 0..3 {
            assert_eq!(closest(&thirds, &wide[i]), Some(thirds[i]));
            assert_eq!(closest(&wide, &thirds[i]), Some(wide[i]));
        }
        // A wide center is the two middle ones of four.
        let four = of("columns-4");
        assert_eq!(closest(&four, &wide[1]), Some(union(&four[1], &four[2])));
        assert_eq!(closest(&halves, &wide[0]), Some(halves[0]));
        assert_eq!(closest(&halves, &wide[2]), Some(halves[1]));
    }

    #[test]
    fn split_move_merge_round_trip() {
        let mut z = vec![Frac(0.0, 0.0, 1.0, 1.0)];
        assert!(split(&mut z, 0, 0.5, true));
        assert_eq!(z.len(), 2);
        let d = divider_at(&z, 0.5, 0.3, 0.01, 0.01).unwrap();
        assert!(d.vertical);
        let p = move_divider(&mut z, d, 0.3);
        assert!((p - 0.3).abs() < 1e-6);
        assert!((z[0].2 - 0.3).abs() < 1e-6 && (z[1].0 - 0.3).abs() < 1e-6);
        // Can't squash a zone below the minimum.
        let d = divider_at(&z, 0.3, 0.5, 0.01, 0.01).unwrap();
        let p = move_divider(&mut z, d, 0.0);
        assert!((p - MIN_SIDE).abs() < 1e-6);
        let d = divider_at(&z, p, 0.5, 0.01, 0.01).unwrap();
        assert!(merge_at(&mut z, d));
        assert_eq!(z.len(), 1);
        assert!((z[0].2 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn dividers_follow_connected_segments() {
        // Priority grid: the horizontal line at 0.5 on the left is separate from the right one.
        let z = preset("priority-grid").unwrap();
        let d = divider_at(&z, 0.1, 0.5, 0.01, 0.01).unwrap();
        assert!(!d.vertical);
        assert!((d.from - 0.0).abs() < 1e-6 && (d.to - 0.25).abs() < 1e-6);
        let mut z2 = z.clone();
        move_divider(&mut z2, d, 0.6);
        assert!((z2[3].3 - 0.5).abs() < 1e-6, "right column untouched");
        assert!((z2[0].3 - 0.6).abs() < 1e-6);
    }

    #[test]
    fn store_round_trips() {
        let mut s = Store::default();
        s.monitors.insert("1".into(), "custom-1".into());
        s.layouts.push(StoredLayout {
            name: "custom-1".into(),
            zones: vec![[0.0, 0.0, 30.0, 100.0], [30.0, 0.0, 70.0, 100.0]],
        });
        let t = toml::to_string_pretty(&s).unwrap();
        let back: Store = toml::from_str(&t).unwrap();
        assert_eq!(back, s);
    }
}
