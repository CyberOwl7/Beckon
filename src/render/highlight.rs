//! Highlights the compositor lays over a surface's drawing: they fade in and
//! out, and pulse, without the surface being drawn again.

use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGISurface;

use super::{Gfx, RectF, Rgba};
use crate::anim::{self, Curve, Run};

/// How long a pulse is from dark to dark, and how many there are at most.
const PULSE_SECS: f32 = 1.25;
const PULSES: f32 = 4.0;
/// Patches kept for highlights that fade out while others fade in.
const MOST: usize = 5;

/// A rounded highlight at `rect` (in DIPs). `key` tells which thing it is on:
/// the same thing keeps its highlight when it moves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark {
    pub key: u64,
    pub rect: RectF,
    pub radius: f32,
    pub color: Rgba,
}

#[derive(Default)]
pub(super) struct Highlights {
    patches: Vec<Patch>,
    /// What the pointer is on.
    on: Option<u64>,
    pulses: Vec<Patch>,
}

impl Highlights {
    /// Moves the highlight to `mark` (None takes it away): the old one fades
    /// out while the new one fades in.
    pub(super) fn show(
        &mut self,
        gfx: &Gfx,
        parent: &IDCompositionVisual,
        mark: Option<Mark>,
        scale: f32,
    ) -> windows::core::Result<()> {
        let mut changed = false;
        if self.on != mark.map(|m| m.key) {
            if let Some(p) = self.patches.iter_mut().find(|p| Some(p.key) == self.on) {
                changed |= p.fade(gfx, 0.0, anim::HOVER_MS)?;
            }
            self.on = None;
        }
        if let Some(m) = mark {
            let i = match self.pick(m.key) {
                Some(i) => i,
                None => {
                    self.patches.push(Patch::new(gfx, parent, m.key)?);
                    self.patches.len() - 1
                }
            };
            let p = &mut self.patches[i];
            p.key = m.key;
            changed |= p.place(gfx, m, scale)?;
            changed |= p.fade(gfx, m.color.3, anim::HOVER_MS)?;
            self.on = Some(m.key);
        }
        if changed {
            unsafe { gfx.dcomp.Commit()? };
        }
        Ok(())
    }

    /// The patch to use for `key`: the one it has, or one that is out of sight,
    /// or (with enough of them) the faintest. None: make another.
    fn pick(&self, key: u64) -> Option<usize> {
        if let Some(i) = self.patches.iter().position(|p| p.key == key) {
            return Some(i);
        }
        let (i, faint) = self
            .patches
            .iter()
            .map(|p| p.run.now())
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        (faint == 0.0 || self.patches.len() >= MOST).then_some(i)
    }

    /// Makes exactly these things pulse. One pulses for about five seconds at
    /// most, whether or not it is taken off before.
    pub(super) fn pulse(
        &mut self,
        gfx: &Gfx,
        parent: &IDCompositionVisual,
        marks: &[Mark],
        scale: f32,
    ) -> windows::core::Result<()> {
        let mut changed = false;
        for p in &mut self.pulses {
            match marks.iter().find(|m| m.key == p.key) {
                Some(m) => changed |= p.place(gfx, *m, scale)?,
                None => changed |= p.fade(gfx, 0.0, anim::POPUP_OUT_MS)?,
            }
        }
        // Gone and out of sight: off the surface.
        self.pulses.retain(|p| {
            let keep = p.pulsing.is_some() || !p.run.done() || p.run.end() > 0.0;
            if !keep {
                let _ = unsafe { parent.RemoveVisual(&p.visual) };
                changed = true;
            }
            keep
        });
        for m in marks {
            let known = self
                .pulses
                .iter()
                .any(|p| p.key == m.key && p.pulsing.is_some());
            if !known {
                let mut p = Patch::new(gfx, parent, m.key)?;
                p.place(gfx, *m, scale)?;
                p.pulse(gfx, m.color.3)?;
                self.pulses.push(p);
                changed = true;
            }
        }
        if changed {
            unsafe { gfx.dcomp.Commit()? };
        }
        Ok(())
    }
}

/// One rounded patch of one colour, as opaque as its effect says.
struct Patch {
    key: u64,
    visual: IDCompositionVisual,
    effect: IDCompositionEffectGroup,
    /// Its size, corners (in 1/8 px) and colour, once drawn.
    look: Option<(u32, u32, u32, [u8; 3])>,
    at: Option<(i32, i32)>,
    run: Run,
    /// Since when it pulses, and how strongly.
    pulsing: Option<(std::time::Instant, f32)>,
}

impl Patch {
    fn new(gfx: &Gfx, parent: &IDCompositionVisual, key: u64) -> windows::core::Result<Patch> {
        unsafe {
            let visual = gfx.dcomp.CreateVisual()?;
            let effect = gfx.dcomp.CreateEffectGroup()?;
            effect.SetOpacity2(0.0)?;
            visual.SetEffect(&effect)?;
            parent.AddVisual(&visual, true, None)?;
            Ok(Patch {
                key,
                visual,
                effect,
                look: None,
                at: None,
                run: Run::new(0.0, 0.0, 0, Curve::Out),
                pulsing: None,
            })
        }
    }

    /// Puts it where `m` is, drawn as `m` says. True if that changed anything.
    fn place(&mut self, gfx: &Gfx, m: Mark, scale: f32) -> windows::core::Result<bool> {
        let px = |v: f32| (v * scale).round();
        let (x, y) = (px(m.rect.x) as i32, px(m.rect.y) as i32);
        let w = (px(m.rect.x + m.rect.w) as i32 - x).max(1) as u32;
        let h = (px(m.rect.y + m.rect.h) as i32 - y).max(1) as u32;
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let rgb = [byte(m.color.0), byte(m.color.1), byte(m.color.2)];
        let look = (w, h, (m.radius * scale * 8.0).round() as u32, rgb);
        let mut changed = false;
        if self.look != Some(look) {
            let content = draw_patch(gfx, w, h, m.radius * scale, m.color.with_alpha(1.0))?;
            unsafe { self.visual.SetContent(&content)? };
            self.look = Some(look);
            changed = true;
        }
        if self.at != Some((x, y)) {
            unsafe {
                self.visual.SetOffsetX2(x as f32)?;
                self.visual.SetOffsetY2(y as f32)?;
            }
            self.at = Some((x, y));
            changed = true;
        }
        Ok(changed)
    }

    /// Fades to `to` from what it is now. True if it wasn't on its way there.
    fn fade(&mut self, gfx: &Gfx, to: f32, ms: u32) -> windows::core::Result<bool> {
        let from = match self.pulsing.take() {
            Some((since, peak)) => pulse_at(since.elapsed().as_secs_f32(), peak),
            None if self.run.end() == to => return Ok(false),
            None => self.run.now(),
        };
        let curve = Curve::Out;
        unsafe {
            if anim::enabled() {
                let a = gfx.animation(from, to, ms, curve)?;
                self.effect.SetOpacity(&a)?;
                self.run = Run::new(from, to, ms, curve);
            } else {
                self.effect.SetOpacity2(to)?;
                self.run = Run::new(to, to, 0, curve);
            }
        }
        Ok(true)
    }

    fn pulse(&mut self, gfx: &Gfx, peak: f32) -> windows::core::Result<()> {
        unsafe {
            let a = gfx.dcomp.CreateAnimation()?;
            // Starts and ends dark: a quarter turn before the middle.
            a.AddSinusoidal(0.0, peak / 2.0, peak / 2.0, 1.0 / PULSE_SECS, 270.0)?;
            a.End((PULSE_SECS * PULSES) as f64, 0.0)?;
            self.effect.SetOpacity(&a)?;
        }
        self.pulsing = Some((std::time::Instant::now(), peak));
        Ok(())
    }
}

/// How bright a pulse is after `secs`.
fn pulse_at(secs: f32, peak: f32) -> f32 {
    if secs >= PULSE_SECS * PULSES {
        return 0.0;
    }
    let turn = secs / PULSE_SECS * std::f32::consts::TAU;
    peak / 2.0 * (1.0 - turn.cos())
}

/// A rounded rectangle of `w` x `h` pixels on a surface of its own.
fn draw_patch(
    gfx: &Gfx,
    w: u32,
    h: u32,
    radius: f32,
    color: Rgba,
) -> windows::core::Result<IDCompositionSurface> {
    unsafe {
        let surface = gfx.dcomp.CreateSurface(
            w,
            h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
        )?;
        // Where on `sheet` (shared with other surfaces) this one is.
        let mut at = POINT::default();
        let sheet: IDXGISurface = surface.BeginDraw(None, &mut at)?;
        let drawn = fill_patch(gfx, &sheet, at, (w as f32, h as f32), radius, color);
        surface.EndDraw()?;
        drawn?;
        Ok(surface)
    }
}

fn fill_patch(
    gfx: &Gfx,
    sheet: &IDXGISurface,
    at: POINT,
    (w, h): (f32, f32),
    radius: f32,
    color: Rgba,
) -> windows::core::Result<()> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        ..Default::default()
    };
    let (x, y) = (at.x as f32, at.y as f32);
    let rect = D2D_RECT_F {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let dc = &gfx.dc;
    unsafe {
        let target = dc.CreateBitmapFromDxgiSurface(sheet, Some(&props))?;
        dc.SetTarget(&target);
        dc.SetDpi(96.0, 96.0);
        dc.BeginDraw();
        // Only this surface's part of the sheet: the rest is others'.
        dc.PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_ALIASED);
        dc.Clear(None);
        let brush = dc.CreateSolidColorBrush(&color.d2d(), None);
        if let Ok(b) = &brush {
            let shape = D2D1_ROUNDED_RECT {
                rect,
                radiusX: radius,
                radiusY: radius,
            };
            dc.FillRoundedRectangle(&shape, b);
        }
        dc.PopAxisAlignedClip();
        let ended = dc.EndDraw(None, None);
        dc.SetTarget(None);
        brush?;
        ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pulse_starts_and_ends_dark() {
        let near = |a: f32, b: f32| (a - b).abs() < 0.001;
        assert!(near(pulse_at(0.0, 0.2), 0.0));
        assert!(near(pulse_at(PULSE_SECS / 2.0, 0.2), 0.2));
        assert!(near(pulse_at(PULSE_SECS, 0.2), 0.0));
        assert!(near(pulse_at(PULSE_SECS * PULSES - 0.001, 0.2), 0.0));
        assert_eq!(pulse_at(60.0, 0.2), 0.0);
    }
}
