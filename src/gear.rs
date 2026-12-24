//! The symbol of Beckon's settings: the ring and dot of the Beckon button with
//! a gear's teeth. Drawn here and not taken from a font or file, so it is
//! sharp at every size and comes in the accent color.

use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

use crate::render::Rgba;

/// Stands for the symbol where an icon-font character goes: `Painter::glyph`
/// draws the symbol for it. (Private use, and not in the icon fonts.)
pub const GLYPH: char = '\u{F0000}';

// The shape, in units from its middle.
const DOT: f32 = 2.5;
const RING: std::ops::RangeInclusive<f32> = 5.7..=8.1;
const TEETH: f32 = 8.0;
/// How far out the teeth reach: the edge of the picture.
const REACH: f32 = 10.6;
const TOOTH_HALF: f32 = 1.6;
const TOOTH_CORNER: f32 = 1.0;

fn inside(x: f32, y: f32) -> bool {
    let d = x.hypot(y);
    if d <= DOT || RING.contains(&d) {
        return true;
    }
    if d < *RING.end() || d > REACH + 0.2 {
        return false;
    }
    // Turned to the nearest tooth: how far along it and how far off its middle.
    let step = std::f32::consts::TAU / TEETH;
    let a = y.atan2(x);
    let off = a - (a / step).round() * step;
    let (along, across) = (d * off.cos(), (d * off.sin()).abs());
    if along > REACH || across > TOOTH_HALF {
        return false;
    }
    let (cx, cy) = (
        along - (REACH - TOOTH_CORNER),
        across - (TOOTH_HALF - TOOTH_CORNER),
    );
    cx <= 0.0 || cy <= 0.0 || cx.hypot(cy) <= TOOTH_CORNER
}

/// How much of each pixel the symbol covers (0 to 1), `px` pixels square.
fn coverage(px: u32) -> Vec<f32> {
    let n = if px <= 64 { 8 } else { 4 };
    let unit = 2.0 * REACH / px as f32;
    let at = |pixel: u32, part: u32| (pixel as f32 + (part as f32 + 0.5) / n as f32) * unit - REACH;
    let mut out = Vec::with_capacity((px * px) as usize);
    for y in 0..px {
        for x in 0..px {
            let hits = (0..n * n)
                .filter(|i| inside(at(x, i % n), at(y, i / n)))
                .count();
            out.push(hits as f32 / (n * n) as f32);
        }
    }
    out
}

/// The symbol as BGRA pixels, `px` square, in `c` (its alpha is not used).
/// `premultiplied` for Direct2D; Windows icons want straight alpha.
pub fn pixels(px: u32, c: Rgba, premultiplied: bool) -> Vec<u8> {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    coverage(px)
        .into_iter()
        .flat_map(|a| {
            let k = if premultiplied { a } else { 1.0 };
            [byte(c.2 * k), byte(c.1 * k), byte(c.0 * k), byte(a)]
        })
        .collect()
}

/// The symbol as a window icon. The caller destroys it.
pub fn icon(px: u32, c: Rgba) -> Option<HICON> {
    let px = px.clamp(8, 256);
    let color = pixels(px, c, false);
    // One bit per pixel, rows padded to 16 bits. Unused next to real alpha.
    let mask = vec![0u8; (px.div_ceil(16) * 2 * px) as usize];
    let size = px as i32;
    unsafe {
        let color = CreateBitmap(size, size, 1, 32, Some(color.as_ptr().cast()));
        let mask = CreateBitmap(size, size, 1, 1, Some(mask.as_ptr().cast()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_a_ring_with_a_dot_and_teeth() {
        assert!(inside(0.0, 0.0)); // the dot
        assert!(!inside(4.0, 0.0)); // the gap around it
        assert!(inside(7.0, 0.0)); // the ring
        assert!(inside(10.0, 0.0) && inside(0.0, -10.0) && inside(7.0, 7.0)); // teeth
        let between = std::f32::consts::PI / 8.0;
        assert!(!inside(10.0 * between.cos(), 10.0 * between.sin()));
        assert!(!inside(REACH, TOOTH_HALF)); // their corners are round
    }

    #[test]
    fn looks_the_same_from_every_side() {
        for px in [16, 21, 24] {
            let c = coverage(px);
            let at = |x: u32, y: u32| c[(y * px + x) as usize];
            for y in 0..px {
                for x in 0..px {
                    assert!((at(x, y) - at(px - 1 - x, y)).abs() < 0.05, "{px}: {x},{y}");
                    assert!((at(x, y) - at(y, x)).abs() < 0.05, "{px}: {x},{y}");
                }
            }
        }
    }

    #[test]
    fn premultiplied_colors_stay_below_their_alpha() {
        let c = Rgba(1.0, 0.5, 0.0, 1.0);
        let p = pixels(20, c, true);
        assert_eq!(p.len(), 20 * 20 * 4);
        assert!(p.chunks_exact(4).all(|q| q[..3].iter().all(|v| *v <= q[3])));
        assert!(p.chunks_exact(4).any(|q| q[3] == 255) && p[3] == 0);
        let s = pixels(20, c, false);
        assert!(s.chunks_exact(4).all(|q| q[..3] == [0, 128, 255]));
    }

    #[test]
    fn makes_a_window_icon() {
        let i = icon(32, Rgba(0.1, 0.7, 0.9, 1.0)).expect("icon");
        unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyIcon(i) }.unwrap();
    }
}
