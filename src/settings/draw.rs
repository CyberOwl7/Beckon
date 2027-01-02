//! Draws the settings window.

use super::*;

pub(super) const ZONE_BUTTONS: [&str; 3] = ["Previous", "Next", "Edit zones"];

/// A choice with more options than this is a button that opens a list.
pub(super) const MAX_INLINE: usize = 12;

/// The part of a control that is that button.
pub(super) const PICK: i32 = -1;

pub(super) fn control_width(p: &Painter, ctl: &Ctl) -> f32 {
    match ctl {
        Ctl::Header | Ctl::Note => 0.0,
        Ctl::Toggle(_) => 96.0,
        Ctl::Choice(options, _) if options.len() > MAX_INLINE => 130.0,
        Ctl::Choice(options, _) => {
            options
                .iter()
                .map(|(_, l)| p.measure(l, 13.0, 400) + 28.0)
                .sum::<f32>()
                - 4.0
        }
        Ctl::Number { .. } => 150.0,
        Ctl::Hotkey(_) => 210.0,
        Ctl::Buttons(labels) => {
            labels
                .iter()
                .map(|l| p.measure(l, 13.0, 400) + 34.0)
                .sum::<f32>()
                - 6.0
        }
        Ctl::Edit => 260.0,
        Ctl::Zones(..) => {
            114.0
                + ZONE_BUTTONS
                    .iter()
                    .map(|l| p.measure(l, 13.0, 400) + 30.0)
                    .sum::<f32>()
        }
    }
}

pub(super) fn draw_switch(p: &Painter, r: RectF, on: bool, hov: bool, theme: &Theme) {
    let grow = if hov { 1.0 } else { 0.0 };
    if on {
        p.fill_round_rect(r, 10.0, theme.accent);
        p.fill_circle(r.x + r.w - 10.0, r.y + 10.0, 6.0 + grow, theme.on_accent);
    } else {
        p.stroke_round_rect(r, 10.0, theme.text_dim, 1.0);
        p.fill_circle(r.x + 10.0, r.y + 10.0, 5.0 + grow, theme.text_dim);
    }
}

impl Settings {
    pub(super) fn row_height(r: &Row) -> f32 {
        match r.ctl {
            Ctl::Header => HEADER_H,
            _ if r.desc.is_empty() => ROW_SHORT_H,
            Ctl::Zones(..) => ROW_H + 8.0,
            _ => ROW_H,
        }
    }

    /// From the top of a row to the top of the next.
    pub(super) fn row_step(r: &Row) -> f32 {
        let gap = if matches!(r.ctl, Ctl::Header) {
            0.0
        } else {
            4.0
        };
        Self::row_height(r) + gap
    }

    pub(super) fn render(&mut self) -> bool {
        let (wp, hp) = self.size_px;
        if wp <= 0 || hp <= 0 {
            return true;
        }
        if self.surface.is_none() {
            match Surface::new(self.hwnd, wp as u32, hp as u32) {
                Ok(s) => self.surface = Some(s),
                Err(e) => {
                    tracing::error!("settings surface failed: {e}");
                    return true;
                }
            }
        } else if let Some(s) = self.surface.as_mut() {
            if let Err(e) = s.resize(wp as u32, hp as u32) {
                tracing::error!("settings resize failed: {e}");
            }
        }
        let s = self.scale();
        let (w, h) = (wp as f32 / s, hp as f32 / s);
        let theme = self.theme;
        let shade = |dark: (u32, f32), light: (u32, f32)| {
            let (rgb, a) = if theme.dark { dark } else { light };
            Rgba::hex(rgb, a)
        };
        let bg = shade((0x202020, 1.0), (0xF3F3F3, 1.0));
        let card = shade((0x2B2B2B, 1.0), (0xFFFFFF, 1.0));
        let field = shade((0xFFFFFF, 0.08), (0x000000, 0.05));
        let Some(surface) = self.surface.as_ref() else {
            return true;
        };
        let mut hits: Vec<(RectF, Hit)> = Vec::new();
        let hover = self.hover;
        let page = self.page;
        let rows = &self.rows;
        let scroll = self.scroll;
        let recording = self.recording.clone();
        let edit_field = self.editing.as_ref().map(|(_, f)| f);
        let search = &self.search;
        let search_focus = self.search_focus;
        let searching = !search.as_str().trim().is_empty();
        let flash = &self.flash;
        let mut bar = self.bar;
        let mut content_h = 0.0;
        let style = |caret: bool| crate::textbox::Style {
            size: 13.0,
            weight: 400,
            text: theme.text,
            selection: crate::textbox::selection_color(theme.accent),
            caret: caret.then_some(theme.text),
        };
        let ok = surface.draw(self.dpi as f32, |p| {
            p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 0.0, bg);

            // Navigation.
            p.glyph(crate::gear::GLYPH, RectF::new(PAD, 18.0, 18.0, 32.0), 18.0, theme.accent);
            p.text("Beckon Settings", RectF::new(PAD + 26.0, 18.0, NAV_W - PAD - 26.0, 32.0), 14.0, 600, false, theme.text);
            // Search box.
            let sb = RectF::new(12.0, 56.0, NAV_W - 24.0, 34.0);
            p.fill_round_rect(sb, 6.0, field);
            if search_focus {
                p.fill_round_rect(RectF::new(sb.x + 4.0, sb.y + sb.h - 2.0, sb.w - 8.0, 2.0), 1.0, theme.accent);
            } else if hover == Some(Hit::Search) {
                p.stroke_round_rect(sb, 6.0, theme.text_dim.fade(0.5), 1.0);
            }
            p.glyph('\u{E721}', RectF::new(sb.x + 6.0, sb.y, 22.0, sb.h), 12.0, theme.text_dim);
            let st = RectF::new(sb.x + 32.0, sb.y, sb.w - 40.0, sb.h);
            if search.as_str().is_empty() && !search_focus {
                p.text("Type to find a setting", st, 13.0, 400, false, theme.text_dim);
            } else {
                crate::textbox::draw(p, search, st, &style(search_focus));
            }
            hits.push((sb, Hit::Search));

            let mut y = 104.0;
            // Closer together when the window is low, to stay clear of the
            // "Show bar" switch below.
            let step = ((h - 64.0 - y) / PAGES.len() as f32).clamp(28.0, 40.0);
            for (i, (pg, label, g)) in PAGES.iter().enumerate() {
                let r = RectF::new(12.0, y, NAV_W - 24.0, step - 2.0);
                y += step;
                if *pg == page && !searching {
                    p.fill_round_rect(r, 6.0, theme.hover);
                    p.fill_round_rect(RectF::new(r.x, r.y + (r.h - 16.0) / 2.0, 3.0, 16.0), 1.5, theme.accent);
                } else if hover == Some(Hit::Nav(i)) {
                    p.fill_round_rect(r, 6.0, theme.hover.fade(0.6));
                }
                p.glyph(*g, RectF::new(r.x + 10.0, r.y, 24.0, r.h), 14.0, theme.text);
                p.text(label, RectF::new(r.x + 44.0, r.y, r.w - 50.0, r.h), 13.5, 400, false, theme.text);
                hits.push((r, Hit::Nav(i)));
            }

            // "Show bar" switch, on every page.
            let show = SHOW_BAR.with(|c| c.get());
            let sr = RectF::new(12.0, h - 56.0, NAV_W - 24.0, 40.0);
            if hover == Some(Hit::ShowBar) {
                p.fill_round_rect(sr, 6.0, theme.hover.fade(0.6));
            }
            p.text("Show bar", RectF::new(sr.x + 10.0, sr.y, sr.w - 70.0, sr.h), 13.0, 400, false, theme.text);
            let tr = RectF::new(sr.x + sr.w - 54.0, sr.y + 10.0, 44.0, 20.0);
            draw_switch(p, tr, show, false, &theme);
            hits.push((sr, Hit::ShowBar));

            // Page content.
            let cx = NAV_W + 8.0;
            let cw = w - cx - PAD;
            let title = if searching {
                "Search results"
            } else {
                PAGES.iter().find(|(pg, _, _)| *pg == page).map_or("", |(_, l, _)| *l)
            };
            let area = RectF::new(cx, 0.0, w - cx, h);
            p.push_clip(area);
            let mut y = 20.0 - scroll;
            p.text(title, RectF::new(cx, y, cw, 44.0), 26.0, 600, false, theme.text);
            y += 64.0;
            for (i, row) in rows.iter().enumerate() {
                let r = RectF::new(cx, y, cw, Settings::row_height(row));
                y += Settings::row_step(row);
                if r.y > h || r.y + r.h < 0.0 {
                    continue;
                }
                if matches!(row.ctl, Ctl::Header) {
                    p.text(&row.title, RectF::new(r.x + 2.0, r.y + 10.0, r.w, r.h - 10.0), 14.0, 600, false, theme.text);
                    if matches!(row.act, Act::GoTo(_)) {
                        let lr = RectF::new(r.x + r.w - 120.0, r.y + 10.0, 120.0, r.h - 10.0);
                        let c = if hover == Some(Hit::Ctl(i, 0)) { theme.accent } else { theme.text_dim };
                        p.text("Open page \u{203A}", lr, 12.5, 400, false, c);
                        hits.push((lr, Hit::Ctl(i, 0)));
                    }
                    continue;
                }
                p.fill_round_rect(r, 6.0, card);
                if flash.contains(&row.title) {
                    p.stroke_round_rect(r, 6.0, theme.accent, 2.0);
                }
                let ctl_w = control_width(p, &row.ctl);
                let tx = r.x + 18.0;
                let tw = (r.w - 36.0 - ctl_w - 16.0).max(80.0);
                if row.desc.is_empty() {
                    p.text(&row.title, RectF::new(tx, r.y, tw, r.h), 14.0, 400, false, theme.text);
                } else {
                    p.text(&row.title, RectF::new(tx, r.y + r.h / 2.0 - 22.0, tw, 22.0), 14.0, 400, false, theme.text);
                    p.text(&row.desc, RectF::new(tx, r.y + r.h / 2.0, tw, 20.0), 12.0, 400, false, theme.text_dim);
                }
                let cr = RectF::new(r.x + r.w - 18.0 - ctl_w, r.y + (r.h - CTL_H) / 2.0, ctl_w, CTL_H);
                let hov = |part: i32| hover == Some(Hit::Ctl(i, part));
                let mut draw_buttons = |labels: &[&str], mut x: f32, pad: f32| {
                    for (k, label) in labels.iter().enumerate() {
                        let bw = p.measure(label, 13.0, 400) + pad;
                        let br = RectF::new(x, cr.y, bw, cr.h);
                        x += bw + 6.0;
                        p.fill_round_rect(br, 5.0, if hov(k as i32) { theme.hover } else { field });
                        p.text(label, br, 13.0, 400, true, theme.text);
                        hits.push((br, Hit::Ctl(i, k as i32)));
                    }
                };
                match &row.ctl {
                    Ctl::Header | Ctl::Note => {}
                    Ctl::Toggle(on) => {
                        let tr = RectF::new(cr.x + cr.w - 44.0, cr.y + 5.0, 44.0, 20.0);
                        let label = if *on { "On" } else { "Off" };
                        p.text(label, RectF::new(cr.x, cr.y, cr.w - 52.0, cr.h), 13.0, 400, false, theme.text);
                        draw_switch(p, tr, *on, hov(0), &theme);
                        hits.push((cr, Hit::Ctl(i, 0)));
                    }
                    Ctl::Choice(options, cur) if options.len() > MAX_INLINE => {
                        p.fill_round_rect(cr, 5.0, if hov(PICK) { theme.hover } else { field });
                        let label = options.iter().find(|(v, _)| v == cur).map_or(cur, |(_, l)| l);
                        p.text(label, RectF::new(cr.x + 12.0, cr.y, cr.w - 40.0, cr.h), 13.0, 400, false, theme.text);
                        p.glyph('\u{E70D}', RectF::new(cr.x + cr.w - 30.0, cr.y, 24.0, cr.h), 10.0, theme.text_dim);
                        hits.push((cr, Hit::Ctl(i, PICK)));
                    }
                    Ctl::Choice(options, cur) => {
                        let mut x = cr.x;
                        for (k, (v, label)) in options.iter().enumerate() {
                            let bw = p.measure(label, 13.0, 400) + 24.0;
                            let br = RectF::new(x, cr.y, bw, cr.h);
                            x += bw + 4.0;
                            let selected = v == cur;
                            if selected {
                                p.fill_round_rect(br, 5.0, theme.accent);
                            } else {
                                p.fill_round_rect(br, 5.0, if hov(k as i32) { theme.hover } else { field });
                            }
                            p.text(label, br, 13.0, 400, true, if selected { theme.on_accent } else { theme.text });
                            hits.push((br, Hit::Ctl(i, k as i32)));
                        }
                    }
                    Ctl::Number { value, unit } => {
                        let minus = RectF::new(cr.x, cr.y, 32.0, cr.h);
                        let plus = RectF::new(cr.x + cr.w - 32.0, cr.y, 32.0, cr.h);
                        for (part, r2, g) in [(-1, minus, '\u{E738}'), (1, plus, '\u{E710}')] {
                            p.fill_round_rect(r2, 5.0, if hov(part) { theme.hover } else { field });
                            p.glyph(g, r2, 11.0, theme.text);
                            hits.push((r2, Hit::Ctl(i, part)));
                        }
                        p.text(&format!("{value} {unit}"), RectF::new(minus.x + 32.0, cr.y, cr.w - 64.0, cr.h), 13.0, 400, true, theme.text);
                    }
                    Ctl::Hotkey(text) => {
                        let br = RectF::new(cr.x, cr.y, cr.w - 36.0, cr.h);
                        let rec = recording.is_some() && matches!(&row.act, Act::Hotkey(k) if recording.as_deref() == Some(k.as_str()));
                        if rec {
                            p.stroke_round_rect(br, 5.0, theme.accent, 2.0);
                        } else {
                            p.fill_round_rect(br, 5.0, if hov(0) { theme.hover } else { field });
                        }
                        let shown = if text.is_empty() { "Off" } else { text.as_str() };
                        p.text(shown, br, 13.0, if rec { 400 } else { 600 }, true, if text.is_empty() { theme.text_dim } else { theme.text });
                        hits.push((br, Hit::Ctl(i, 0)));
                        let xr = RectF::new(cr.x + cr.w - 32.0, cr.y, 32.0, cr.h);
                        if hov(1) {
                            p.fill_round_rect(xr, 5.0, theme.hover);
                        }
                        p.glyph('\u{E711}', xr, 10.0, theme.text_dim);
                        hits.push((xr, Hit::Ctl(i, 1)));
                    }
                    Ctl::Buttons(labels) => {
                        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                        draw_buttons(&labels, cr.x, 28.0);
                    }
                    Ctl::Edit => {
                        p.fill_round_rect(cr, 5.0, field);
                        p.stroke_round_rect(cr, 5.0, theme.accent, 2.0);
                        let tr = cr.inset(10.0, 0.0);
                        if let Some(f) = edit_field {
                            crate::textbox::draw(p, f, tr, &style(true));
                        }
                        hits.push((cr, Hit::Ctl(i, 0)));
                    }
                    Ctl::Zones(fracs) => {
                        let pv = RectF::new(cr.x, r.y + (r.h - 44.0) / 2.0, 104.0, 44.0);
                        p.fill_round_rect(pv, 4.0, field);
                        for f in fracs {
                            let z = RectF::new(pv.x + 3.0 + f.0 * (pv.w - 6.0), pv.y + 3.0 + f.1 * (pv.h - 6.0), f.2 * (pv.w - 6.0), f.3 * (pv.h - 6.0)).inset(1.5, 1.5);
                            p.fill_round_rect(z, 2.0, theme.accent.with_alpha(0.55));
                        }
                        draw_buttons(&ZONE_BUTTONS, pv.x + pv.w + 10.0, 24.0);
                    }
                }
            }
            content_h = y + scroll + 20.0;
            p.pop_clip();
            bar.set(RectF::new(w - 14.0, 4.0, 14.0, h - 8.0), scroll, h, content_h);
            bar.draw(p, &theme);
        });
        self.bar = bar;
        self.content_h = content_h;
        self.hits = hits;
        ok
    }
}
