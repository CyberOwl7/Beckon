//! Settings by keyboard, numbers changed with the slider or the keyboard, and
//! the message at the bottom.

use super::*;

impl Settings {
    fn here(&self) -> Hit {
        let page = PAGES.iter().position(|(p, _, _)| *p == self.page);
        Hit::Nav(page.unwrap_or(0))
    }

    /// Everywhere Tab stops, in order.
    fn stops(&self) -> Vec<Hit> {
        let mut all = vec![Hit::Search];
        if self.search.as_str().trim().is_empty() {
            all.push(self.here());
        }
        all.extend(self.row_stops());
        if self.said.as_ref().is_some_and(|s| s.undo.is_some()) {
            all.push(Hit::Undo);
        }
        all.push(Hit::ShowBar);
        all
    }

    fn row_stops(&self) -> impl DoubleEndedIterator<Item = Hit> + '_ {
        let rows = self.rows.iter().enumerate();
        rows.filter_map(|(i, r)| Some(Hit::Ctl(i, r.stop()?)))
    }

    /// Tab, or with `back` Shift+Tab.
    pub(super) fn step_focus(&mut self, back: bool) {
        let all = self.stops();
        // The first time, Tab goes to the page itself.
        let from = if self.search_focus {
            Hit::Search
        } else {
            self.focus.unwrap_or(self.here())
        };
        let at = all.iter().position(|s| same_stop(*s, from)).unwrap_or(0);
        let to = all[next(at, all.len(), back)];
        self.put_focus(to);
    }

    /// The arrows, from row to row.
    pub(super) fn step_row(&mut self, back: bool) {
        let rows: Vec<Hit> = self.row_stops().collect();
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let at = self
            .focus
            .and_then(|f| rows.iter().position(|s| same_stop(*s, f)));
        let to = match (at, back) {
            (Some(i), true) => i.saturating_sub(1),
            (Some(i), false) => (i + 1).min(last),
            (None, true) => last,
            (None, false) => 0,
        };
        self.put_focus(rows[to]);
    }

    pub(super) fn put_focus(&mut self, to: Hit) {
        self.search_focus = to == Hit::Search;
        self.focus = (!self.search_focus).then_some(to);
        if let Hit::Ctl(i, _) = to {
            self.show_row(i);
        }
    }

    /// Scrolls row `i` into view.
    pub(super) fn show_row(&mut self, i: usize) {
        let Some(p) = self.places.get(i) else {
            return;
        };
        let (top, bottom) = (p.y - 24.0, p.y + p.h + 24.0);
        let h = self.size_px.1 as f32 / self.scale();
        self.coast.stop();
        // The first row brings the page's title with it.
        let top = if i <= 1 { 0.0 } else { top };
        self.scroll = self.scroll.max(bottom - h).min(top);
        self.clamp_scroll();
    }

    /// What a number is now, which may not be saved yet.
    pub(super) fn number(&self, path: &[String], saved: i64) -> i64 {
        match &self.sliding {
            Some(s) if s.path == path => s.value,
            _ => saved,
        }
    }

    /// The mouse went down at `x`, `y`: whether that is on a slider.
    pub(super) fn slide_from(&mut self, x: f32, y: f32) -> bool {
        let Some(Hit::Ctl(i, SLIDE)) = self.hit(x, y) else {
            return false;
        };
        let Some((Act::Number(path, ..), Ctl::Number { value, .. })) =
            self.rows.get(i).map(|r| (r.act.clone(), r.ctl.clone()))
        else {
            return false;
        };
        let value = self.number(&path, value);
        self.sliding = Some(Sliding {
            path,
            value,
            saved: true,
            held: Some(i),
        });
        self.slide_to(x);
        true
    }

    /// The mouse moved to `x`. False when it doesn't hold a slider.
    pub(super) fn slide_to(&mut self, x: f32) -> bool {
        let Some(i) = self.sliding.as_ref().and_then(|s| s.held) else {
            return false;
        };
        let track = self.hits.iter().find(|(_, h)| *h == Hit::Ctl(i, SLIDE));
        let (Some((r, _)), Some(Act::Number(_, range, step))) =
            (track, self.rows.get(i).map(|r| &r.act))
        else {
            return true;
        };
        let part = (x - r.x - KNOB) / (r.w - 2.0 * KNOB);
        let to = at_part(part, range, *step);
        self.slide_value(to);
        true
    }

    fn slide_value(&mut self, to: i64) {
        let Some(s) = self.sliding.as_mut().filter(|s| s.value != to) else {
            return;
        };
        s.value = to;
        // One timer for all changes until it runs, so that what is changed
        // can be seen while it is.
        if std::mem::replace(&mut s.saved, false) {
            unsafe { SetTimer(Some(self.hwnd), TIMER_SLIDE, 150, None) };
        }
    }

    /// Changes the number of row `i` by `steps`.
    fn nudge(&mut self, i: usize, steps: i64) {
        let Some((Act::Number(path, range, step), Ctl::Number { value, .. })) =
            self.rows.get(i).map(|r| (r.act.clone(), r.ctl.clone()))
        else {
            return;
        };
        let now = self.number(&path, value);
        if self.sliding.as_ref().is_none_or(|s| s.path != path) {
            self.sliding = Some(Sliding {
                path,
                value: now,
                saved: true,
                held: None,
            });
        }
        self.slide_value((now + steps * step).clamp(*range.start(), *range.end()));
    }
}

/// Whether two stops are the same one: a row is one, whatever its part.
fn same_stop(a: Hit, b: Hit) -> bool {
    match (a, b) {
        (Hit::Ctl(a, _), Hit::Ctl(b, _)) => a == b,
        (Hit::Nav(_), Hit::Nav(_)) => true,
        _ => a == b,
    }
}

fn next(at: usize, len: usize, back: bool) -> usize {
    (at + if back { len - 1 } else { 1 }) % len
}

/// The number at `part` (0 to 1) of a slider.
fn at_part(part: f32, range: &std::ops::RangeInclusive<i64>, step: i64) -> i64 {
    let (lo, hi) = (*range.start(), *range.end());
    let at = part.clamp(0.0, 1.0) * (hi - lo) as f32;
    (lo + (at / step as f32).round() as i64 * step).min(hi)
}

/// Saves a number that was changed.
pub(super) fn save_slide() {
    let change = with_settings(|s| {
        let d = s.sliding.as_mut()?;
        let new = !std::mem::replace(&mut d.saved, true);
        let change = new.then(|| (d.path.clone(), d.value));
        Some((change, d.held.is_some()))
    });
    let Some((change, held)) = change.flatten() else {
        return;
    };
    if let Some((path, value)) = change {
        write_value(&path, Some(value.into()));
    }
    with_settings(|s| {
        if !held {
            s.sliding = None;
        }
        s.reload();
    });
}

/// The mouse let go of a slider, if it held one.
pub(super) fn end_slide() -> bool {
    let held = holds(|s| s.sliding.as_mut().is_some_and(|d| d.held.take().is_some()));
    if held {
        save_slide();
    }
    held
}

/// Says something at the bottom of the window for a while. With `undo`, it
/// has a button for that.
pub(super) fn say(text: impl Into<String>, undo: Option<Box<dyn FnOnce()>>) {
    let text = text.into();
    let ms = if undo.is_some() { 8000 } else { 5000 };
    with_settings(|s| {
        s.said = Some(Said { text, undo });
        unsafe { SetTimer(Some(s.hwnd), TIMER_SAID, ms, None) };
    });
}

/// A key while no text box has the keyboard. False for keys that mean nothing.
pub(super) fn focus_key(vk: VIRTUAL_KEY) -> bool {
    if down(VK_CONTROL) || down(VK_MENU) {
        return false;
    }
    let Some((focus, row)) = with_settings(|s| {
        let row = match s.focus {
            Some(Hit::Ctl(i, _)) => s.rows.get(i).cloned(),
            _ => None,
        };
        (s.focus, row)
    }) else {
        return false;
    };
    let by = match vk {
        VK_LEFT | VK_UP => -1,
        _ => 1,
    };
    match vk {
        VK_TAB => {
            with_settings(|s| s.step_focus(down(VK_SHIFT)));
        }
        VK_UP | VK_DOWN => {
            if let Some(Hit::Nav(i)) = focus {
                let to = (i as i32 + by).clamp(0, PAGES.len() as i32 - 1) as usize;
                with_settings(|s| {
                    s.set_page(PAGES[to].0);
                    s.focus = Some(Hit::Nav(to));
                });
            } else {
                with_settings(|s| s.step_row(by < 0));
            }
        }
        VK_PRIOR | VK_NEXT | VK_HOME | VK_END => {
            with_settings(|s| {
                let h = s.size_px.1 as f32 / s.scale() - 80.0;
                let by = match vk {
                    VK_PRIOR => -h,
                    VK_NEXT => h,
                    VK_HOME => -s.content_h,
                    _ => s.content_h,
                };
                s.coast.stop();
                s.scroll_by(by);
            });
        }
        VK_ESCAPE => return holds(|s| s.focus.take().is_some()) && repaint(),
        VK_LEFT | VK_RIGHT => {
            let (Some(Hit::Ctl(i, part)), Some(row)) = (focus, row) else {
                return false;
            };
            match &row.ctl {
                Ctl::Choice(..) | Ctl::Cards(..) => {
                    let to = row.stop().unwrap_or(0) + by;
                    if (0..row.options().len() as i32).contains(&to) {
                        click(Hit::Ctl(i, to));
                    }
                }
                Ctl::Number { .. } => {
                    with_settings(|s| s.nudge(i, by as i64));
                }
                Ctl::Toggle(on) if *on != (by > 0) => click(Hit::Ctl(i, 0)),
                Ctl::Note if row.fold.is_some() => {
                    let open = holds(|s| row.fold.is_some_and(|f| s.open_folds.contains(f)));
                    if open != (by > 0) {
                        click(Hit::Ctl(i, FOLD));
                    }
                }
                _ => {
                    let to = (part + by).clamp(0, row.buttons() - 1);
                    with_settings(|s| s.focus = Some(Hit::Ctl(i, to)));
                }
            }
        }
        VK_SPACE | VK_RETURN => {
            let Some(hit) = focus else {
                return false;
            };
            match (hit, row.map(|r| r.ctl)) {
                (Hit::Nav(_), _) => {
                    with_settings(|s| s.step_row(false));
                }
                (Hit::Ctl(i, _), Some(Ctl::Choice(..))) => {
                    if holds(|s| s.places.get(i).is_some_and(|p| p.list)) {
                        click(Hit::Ctl(i, PICK));
                    }
                }
                (Hit::Ctl(..), Some(Ctl::Cards(..))) => {}
                (hit, _) => click(hit),
            }
        }
        _ => return false,
    }
    repaint()
}

fn repaint() -> bool {
    paint();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slider_gives_whole_steps_within_its_limits() {
        assert_eq!(at_part(-1.0, &(24..=64), 2), 24);
        assert_eq!(at_part(0.0, &(24..=64), 2), 24);
        assert_eq!(at_part(0.5, &(24..=64), 2), 44);
        assert_eq!(at_part(0.51, &(24..=64), 2), 44);
        assert_eq!(at_part(2.0, &(24..=64), 2), 64);
        // The end is there even if the steps don't come to it.
        assert_eq!(at_part(1.0, &(0..=10), 3), 9);
        assert_eq!(at_part(1.0, &(0..=11), 3), 11);
    }

    #[test]
    fn tab_goes_around() {
        assert_eq!(next(0, 3, false), 1);
        assert_eq!(next(2, 3, false), 0);
        assert_eq!(next(0, 3, true), 2);
        assert!(same_stop(Hit::Ctl(4, 0), Hit::Ctl(4, 2)));
        assert!(!same_stop(Hit::Ctl(4, 0), Hit::Ctl(5, 0)));
    }
}
