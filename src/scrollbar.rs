//! A scroll bar the mouse can drag: a thin mark at the right edge of a list
//! that grows under the pointer.

use crate::render::{Painter, RectF};
use crate::theme::Theme;

/// The mark is never shorter than this, so it can be caught.
const SHORTEST: f32 = 28.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct ScrollBar {
    /// Where the pointer can take it. The mark is at its right edge.
    zone: RectF,
    /// The list shows `view` of `total` from `at` on, in DIPs.
    at: f32,
    view: f32,
    total: f32,
    hot: bool,
    /// While it is dragged: where on the mark it is held, from its top.
    held: Option<f32>,
}

impl ScrollBar {
    /// Where the bar is and what it shows, from now on.
    pub fn set(&mut self, zone: RectF, at: f32, view: f32, total: f32) {
        (self.zone, self.at, self.view, self.total) = (zone, at, view, total);
    }

    /// There is no list to scroll right now.
    pub fn clear(&mut self) {
        self.set(RectF::default(), 0.0, 0.0, 0.0);
    }

    /// The mark's top and height. None when all of the list shows.
    fn mark(&self) -> Option<(f32, f32)> {
        if self.view <= 0.0 || self.total <= self.view + 0.5 || self.zone.h <= 0.0 {
            return None;
        }
        let h = (self.zone.h * self.view / self.total)
            .max(SHORTEST)
            .min(self.zone.h);
        let part = (self.at / (self.total - self.view)).clamp(0.0, 1.0);
        Some((self.zone.y + (self.zone.h - h) * part, h))
    }

    pub fn draw(&self, p: &Painter, theme: &Theme) {
        let Some((y, h)) = self.mark() else { return };
        let on = self.hot || self.held.is_some();
        let w = if on { 6.0 } else { 3.0 };
        let x = self.zone.x + self.zone.w - 2.0 - w;
        let color = theme.text_dim.with_alpha(if on { 0.9 } else { 0.6 });
        p.fill_round_rect(RectF::new(x, y, w, h), w / 2.0, color);
    }

    /// The button went down at (x, y): true if that is on the bar, which is
    /// held from then on. Off the mark, the mark comes to the pointer.
    pub fn press(&mut self, x: f32, y: f32) -> bool {
        let Some((top, h)) = self.mark().filter(|_| self.zone.contains(x, y)) else {
            return false;
        };
        let on_mark = y >= top && y < top + h;
        self.held = Some(if on_mark { y - top } else { h / 2.0 });
        true
    }

    /// Where the list goes while the bar is held, with the pointer at `y`.
    pub fn drag(&self, y: f32) -> Option<f32> {
        let held = self.held?;
        let (_, h) = self.mark()?;
        let room = (self.zone.h - h).max(1.0);
        let part = ((y - held - self.zone.y) / room).clamp(0.0, 1.0);
        Some(part * (self.total - self.view))
    }

    pub fn held(&self) -> bool {
        self.held.is_some()
    }

    /// The button went up. True if the bar was held.
    pub fn release(&mut self) -> bool {
        self.held.take().is_some()
    }

    /// The pointer is at (x, y), or gone. True if the bar looks different now.
    pub fn hover(&mut self, at: Option<(f32, f32)>) -> bool {
        let hot = self.mark().is_some() && at.is_some_and(|(x, y)| self.zone.contains(x, y));
        std::mem::replace(&mut self.hot, hot) != hot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(at: f32) -> ScrollBar {
        let mut b = ScrollBar::default();
        // 200 of 1000 show: the mark is 40 of 200 high.
        b.set(RectF::new(90.0, 10.0, 10.0, 200.0), at, 200.0, 1000.0);
        b
    }

    #[test]
    fn a_held_mark_follows_the_pointer() {
        let mut b = bar(400.0);
        assert_eq!(b.mark(), Some((90.0, 40.0)));
        assert!(b.press(95.0, 100.0));
        // Taking it moves nothing.
        assert_eq!(b.drag(100.0), Some(400.0));
        assert_eq!(b.drag(140.0), Some(600.0));
        // It stops at the ends.
        assert_eq!(b.drag(-500.0), Some(0.0));
        assert_eq!(b.drag(900.0), Some(800.0));
        assert!(b.release());
        assert_eq!(b.drag(140.0), None);
        assert!(!b.release());
    }

    #[test]
    fn a_click_beside_the_mark_brings_it_there() {
        let mut b = bar(0.0);
        assert!(b.press(95.0, 190.0));
        assert_eq!(b.drag(190.0), Some(800.0));
        assert!(!bar(0.0).press(80.0, 100.0));
    }

    #[test]
    fn a_short_list_has_no_bar() {
        let mut b = bar(0.0);
        b.set(RectF::new(90.0, 10.0, 10.0, 200.0), 0.0, 200.0, 200.0);
        assert!(!b.press(95.0, 20.0));
        assert!(!b.hover(Some((95.0, 20.0))));
        // A very long one keeps a mark that can be caught.
        b.set(RectF::new(90.0, 10.0, 10.0, 200.0), 0.0, 200.0, 1_000_000.0);
        assert_eq!(b.mark(), Some((10.0, SHORTEST)));
        b.clear();
        assert_eq!(b.mark(), None);
    }
}
