//! Draws the settings window.

use super::*;

pub(super) const ZONE_BUTTONS: [&str; 3] = ["Previous", "Next", "Edit zones"];

/// A choice with more options than this is a button that opens a list, and so
/// is one that would take more than this share of its row.
const MAX_INLINE: usize = 12;
const MAX_SHARE: f32 = 0.55;

/// From the end of a slider to the middle of its knob there.
pub(super) const KNOB: f32 = 8.0;
const SLIDER_W: f32 = 150.0;
const NUMBER_W: f32 = 76.0;

/// The least height of a card's picture, and of the gaps in it.
const CARD_PIC: f32 = 64.0;
const CARD_GAP: f32 = 10.0;
/// Where the rows of a page begin, below its title.
const ROWS_TOP: f32 = 84.0;

fn measure(text: &str) -> f32 {
    crate::render::measure(text, 13.0, 400)
}

/// How wide the control of a row `room` wide is, and whether it is a list.
fn control_width(ctl: &Ctl, room: f32) -> (f32, bool) {
    let w = match ctl {
        Ctl::Header | Ctl::Cards(..) => 0.0,
        Ctl::Note => 28.0,
        Ctl::Toggle(_) => 96.0,
        Ctl::Choice(options, _) => {
            let widths = options.iter().map(|(_, l)| measure(l));
            let all = widths.clone().map(|w| w + 28.0).sum::<f32>() - 4.0;
            if options.len() > MAX_INLINE || all > room * MAX_SHARE {
                let widest = widths.fold(0.0, f32::max) + 52.0;
                return (widest.clamp(130.0, (room * MAX_SHARE).max(130.0)), true);
            }
            all
        }
        Ctl::Number { .. } => SLIDER_W + 12.0 + NUMBER_W,
        Ctl::Hotkey(_) => 210.0,
        Ctl::Buttons(labels) => labels.iter().map(|l| measure(l) + 34.0).sum::<f32>() - 6.0,
        Ctl::Edit => 260.0,
        Ctl::Zones(..) => 114.0 + ZONE_BUTTONS.iter().map(|l| measure(l) + 30.0).sum::<f32>(),
    };
    (w, false)
}

/// How many of `n` cards fit beside each other, and how wide they are.
fn card_columns(n: usize, row_w: f32) -> (usize, f32) {
    let width = |n: usize| (row_w - 36.0 - CARD_GAP * (n as f32 - 1.0)) / n as f32;
    let fits = width(n) >= 110.0 * crate::render::text_scale();
    let columns = if fits { n } else { n.div_ceil(2) };
    (columns, width(columns))
}

/// How high cards `w` wide are.
fn card_height(cards: &[(String, String, String)], w: f32) -> f32 {
    let lines = cards.iter().map(|c| card_text(&c.2, w).len());
    let text = lines.max().unwrap_or(0) as f32 * line_height(16.0);
    CARD_PIC + 12.0 + line_height(24.0) + text + 12.0
}

/// The text under a card's name, `w` wide with the card.
fn card_text(text: &str, w: f32) -> crate::render::Lines {
    crate::render::wrap(text, 12.0, 400, w - 20.0, 4)
}

fn line_height(size: f32) -> f32 {
    size * crate::render::text_scale().max(1.0)
}

/// A screen with Beckon's bar on it, in the style `mode`.
fn draw_screen(p: &Painter, r: RectF, mode: &str, top: bool, theme: &Theme) {
    let screen = theme.text.fade(0.10);
    p.fill_round_rect(r, 4.0, screen);
    let window = theme.text.fade(0.16);
    let line = theme.accent;
    let (bar, h) = match mode {
        "centered" => (Some((r.w * 0.34, 3.0)), 7.0),
        "floating" => (Some((r.w - 10.0, 3.0)), 7.0),
        "docked" => (Some((r.w, 0.0)), 7.0),
        _ => (None, 0.0),
    };
    // A docked bar takes its room from the windows.
    let taken = if mode == "docked" { h } else { 0.0 };
    let space = RectF::new(r.x, r.y + if top { taken } else { 0.0 }, r.w, r.h - taken);
    p.fill_round_rect(space.inset(r.w * 0.12, 7.0), 2.0, window);
    if let Some((w, gap)) = bar {
        let y = if top { r.y + gap } else { r.y + r.h - gap - h };
        let round = if gap > 0.0 { 3.5 } else { 1.0 };
        let br = RectF::new(r.x + (r.w - w) / 2.0, y, w, h);
        p.fill_round_rect(br, round, line);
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

/// What the ring around `focus` goes around: a button, or a whole control.
fn ring(focus: Hit, rows: &[Row], hits: &[(RectF, Hit)]) -> Option<RectF> {
    let whole = match focus {
        Hit::Ctl(i, _) => !matches!(
            rows.get(i)?.ctl,
            Ctl::Buttons(_) | Ctl::Hotkey(_) | Ctl::Zones(_)
        ),
        _ => false,
    };
    let mine = |h: &Hit| match (focus, h) {
        (Hit::Ctl(a, _), Hit::Ctl(b, _)) if whole => a == *b,
        _ => focus == *h,
    };
    let mut of = hits.iter().filter(|(_, h)| mine(h)).map(|(r, _)| *r);
    let first = of.next()?;
    Some(of.fold(first, |a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        let (right, bottom) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
        RectF::new(x, y, right - x, bottom - y)
    }))
}

impl Settings {
    /// Where each row goes, and how long its texts are. Again whenever the
    /// rows or the size of the window change.
    pub(super) fn lay_out(&mut self) {
        let w = self.size_px.0 as f32 / self.scale();
        let full = (w - NAV_W - 8.0 - PAD).max(200.0);
        let mut y = ROWS_TOP;
        // A heading has room above it already.
        if self
            .rows
            .first()
            .is_some_and(|r| matches!(r.ctl, Ctl::Header))
        {
            y -= 14.0;
        }
        self.places.clear();
        for r in &self.rows {
            let row_w = full - r.indent();
            let (ctl_w, list) = control_width(&r.ctl, row_w - 36.0);
            let text_w = (row_w - 36.0 - ctl_w - 16.0).max(80.0);
            let title = crate::render::wrap(&r.title, 14.0, 400, text_w, 2);
            let desc = crate::render::wrap(&r.desc, 12.0, 400, text_w, 8);
            let h = match &r.ctl {
                Ctl::Header => HEADER_H,
                Ctl::Cards(cards, _) => {
                    let (columns, cw) = card_columns(cards.len(), row_w);
                    let down = cards.len().div_ceil(columns) as f32;
                    44.0 + down * (card_height(cards, cw) + CARD_GAP) - CARD_GAP + 14.0
                }
                ctl => {
                    let text = title.len() as f32 * line_height(22.0)
                        + desc.len() as f32 * line_height(17.0);
                    let least = match ctl {
                        Ctl::Zones(..) => ROW_H + 8.0,
                        _ if r.desc.is_empty() => ROW_SHORT_H,
                        _ => ROW_H,
                    };
                    least.max(text + 22.0)
                }
            };
            self.places.push(Place {
                y,
                h,
                title,
                desc,
                ctl_w,
                list,
            });
            y += h + if matches!(r.ctl, Ctl::Header) {
                0.0
            } else {
                4.0
            };
        }
        self.content_h = y + 20.0;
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
        let Some(surface) = self.surface.take() else {
            return true;
        };
        let s = self.scale();
        let size = (wp as f32 / s, hp as f32 / s);
        let ok = surface.draw(self.dpi as f32, |p| self.draw(p, size));
        self.surface = Some(surface);
        ok
    }

    /// The whole window, `w` by `h` DIPs.
    pub(super) fn draw(&mut self, p: &Painter, (w, h): (f32, f32)) {
        let theme = self.theme;
        let shade = |dark: (u32, f32), light: (u32, f32)| {
            let (rgb, a) = if theme.dark { dark } else { light };
            Rgba::hex(rgb, a)
        };
        let bg = shade((0x202020, 1.0), (0xF3F3F3, 1.0));
        let card = shade((0x2B2B2B, 1.0), (0xFFFFFF, 1.0));
        let field = shade((0xFFFFFF, 0.08), (0x000000, 0.05));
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
        let content_h = self.content_h;
        let places = &self.places;
        let open_folds = &self.open_folds;
        let sliding = &self.sliding;
        let focus = self.focus;
        let said = self
            .said
            .as_ref()
            .map(|s| (s.text.as_str(), s.undo.is_some()));
        let top_edge = self.cfg.bar.edge_for(self.bar_monitor) == crate::config::Edge::Top;
        let style = |caret: bool| crate::textbox::Style {
            size: 13.0,
            weight: 400,
            text: theme.text,
            selection: crate::textbox::selection_color(theme.accent),
            caret: caret.then_some(theme.text),
        };
        {
            p.fill_round_rect(RectF::new(0.0, 0.0, w, h), 0.0, bg);

            // Navigation.
            p.glyph(
                crate::gear::GLYPH,
                RectF::new(PAD, 18.0, 18.0, 32.0),
                18.0,
                theme.accent,
            );
            p.text(
                "Beckon Settings",
                RectF::new(PAD + 26.0, 18.0, NAV_W - PAD - 26.0, 32.0),
                14.0,
                600,
                false,
                theme.text,
            );
            // Search box.
            let sb = RectF::new(12.0, 56.0, NAV_W - 24.0, 34.0);
            p.fill_round_rect(sb, 6.0, field);
            if search_focus {
                p.fill_round_rect(
                    RectF::new(sb.x + 4.0, sb.y + sb.h - 2.0, sb.w - 8.0, 2.0),
                    1.0,
                    theme.accent,
                );
            } else if hover == Some(Hit::Search) {
                p.stroke_round_rect(sb, 6.0, theme.text_dim.fade(0.5), 1.0);
            }
            p.glyph(
                '\u{E721}',
                RectF::new(sb.x + 6.0, sb.y, 22.0, sb.h),
                12.0,
                theme.text_dim,
            );
            let st = RectF::new(sb.x + 32.0, sb.y, sb.w - 40.0, sb.h);
            if search.as_str().is_empty() && !search_focus {
                p.text(
                    "Type to find a setting",
                    st,
                    13.0,
                    400,
                    false,
                    theme.text_dim,
                );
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
                    p.fill_round_rect(
                        RectF::new(r.x, r.y + (r.h - 16.0) / 2.0, 3.0, 16.0),
                        1.5,
                        theme.accent,
                    );
                } else if hover == Some(Hit::Nav(i)) {
                    p.fill_round_rect(r, 6.0, theme.hover.fade(0.6));
                }
                p.glyph(*g, RectF::new(r.x + 10.0, r.y, 24.0, r.h), 14.0, theme.text);
                p.text(
                    label,
                    RectF::new(r.x + 44.0, r.y, r.w - 50.0, r.h),
                    13.5,
                    400,
                    false,
                    theme.text,
                );
                hits.push((r, Hit::Nav(i)));
            }

            // "Show bar" switch, on every page.
            let show = SHOW_BAR.with(|c| c.get());
            let sr = RectF::new(12.0, h - 56.0, NAV_W - 24.0, 40.0);
            if hover == Some(Hit::ShowBar) {
                p.fill_round_rect(sr, 6.0, theme.hover.fade(0.6));
            }
            p.text(
                "Show bar",
                RectF::new(sr.x + 10.0, sr.y, sr.w - 70.0, sr.h),
                13.0,
                400,
                false,
                theme.text,
            );
            let tr = RectF::new(sr.x + sr.w - 54.0, sr.y + 10.0, 44.0, 20.0);
            draw_switch(p, tr, show, false, &theme);
            hits.push((sr, Hit::ShowBar));
            if let Some(r) = focus
                .filter(|f| matches!(f, Hit::Nav(_) | Hit::ShowBar))
                .and_then(|f| ring(f, rows, &hits))
            {
                p.stroke_round_rect(r, 6.0, theme.text, 2.0);
            }

            // Page content.
            let cx = NAV_W + 8.0;
            let cw = w - cx - PAD;
            let title = if searching {
                "Search results"
            } else {
                PAGES
                    .iter()
                    .find(|(pg, _, _)| *pg == page)
                    .map_or("", |(_, l, _)| *l)
            };
            let area = RectF::new(cx, 0.0, w - cx, h);
            p.push_clip(area);
            let y = 20.0 - scroll;
            p.text(
                title,
                RectF::new(cx, y, cw, 44.0),
                26.0,
                600,
                false,
                theme.text,
            );
            for (i, (row, place)) in rows.iter().zip(places).enumerate() {
                let inset = row.indent();
                let r = RectF::new(cx + inset, place.y - scroll, cw - inset, place.h);
                if r.y > h || r.y + r.h < 0.0 {
                    continue;
                }
                if matches!(row.ctl, Ctl::Header) {
                    p.text(
                        &row.title,
                        RectF::new(r.x + 2.0, r.y + 10.0, r.w, r.h - 10.0),
                        14.0,
                        600,
                        false,
                        theme.text,
                    );
                    if matches!(row.act, Act::GoTo(_)) {
                        let lr = RectF::new(r.x + r.w - 120.0, r.y + 10.0, 120.0, r.h - 10.0);
                        let c = if hover == Some(Hit::Ctl(i, 0)) {
                            theme.accent
                        } else {
                            theme.text_dim
                        };
                        p.text("Open page \u{203A}", lr, 12.5, 400, false, c);
                        hits.push((lr, Hit::Ctl(i, 0)));
                    }
                    continue;
                }
                p.fill_round_rect(r, 6.0, card);
                if flash.contains(&row.title) {
                    p.stroke_round_rect(r, 6.0, theme.accent, 2.0);
                }
                let ctl_w = place.ctl_w;
                let tx = r.x + 18.0;
                let tw = (r.w - 36.0 - ctl_w - 16.0).max(80.0);
                if let Ctl::Cards(cards, cur) = &row.ctl {
                    p.text(
                        &row.title,
                        RectF::new(tx, r.y + 12.0, tw, 24.0),
                        14.0,
                        400,
                        false,
                        theme.text,
                    );
                    let (columns, cw) = card_columns(cards.len(), r.w);
                    let ch = card_height(cards, cw);
                    for (k, (v, label, text)) in cards.iter().enumerate() {
                        let c = RectF::new(
                            tx + (k % columns) as f32 * (cw + CARD_GAP),
                            r.y + 44.0 + (k / columns) as f32 * (ch + CARD_GAP),
                            cw,
                            ch,
                        );
                        let part = Hit::Ctl(i, k as i32);
                        p.fill_round_rect(
                            c,
                            6.0,
                            if hover == Some(part) {
                                theme.hover
                            } else {
                                field
                            },
                        );
                        if v == cur {
                            p.stroke_round_rect(c, 6.0, theme.accent, 2.0);
                        }
                        let screen = RectF::new(c.x + 10.0, c.y + 10.0, c.w - 20.0, CARD_PIC - 8.0);
                        draw_screen(p, screen, v, top_edge, &theme);
                        let mut y = c.y + CARD_PIC + 8.0;
                        let h = line_height(24.0);
                        p.text(
                            label,
                            RectF::new(c.x + 10.0, y, c.w - 20.0, h),
                            13.0,
                            600,
                            false,
                            theme.text,
                        );
                        y += h;
                        for line in card_text(text, cw).iter() {
                            let h = line_height(16.0);
                            p.text(
                                line,
                                RectF::new(c.x + 10.0, y, c.w - 16.0, h),
                                12.0,
                                400,
                                false,
                                theme.text_dim,
                            );
                            y += h;
                        }
                        hits.push((c, part));
                    }
                    continue;
                }
                let (th, dh) = (line_height(22.0), line_height(17.0));
                let text_h = place.title.len() as f32 * th + place.desc.len() as f32 * dh;
                let mut ty = r.y + (r.h - text_h) / 2.0;
                let lines = place.title.iter().map(|l| (l, th, 14.0, theme.text));
                let lines = lines.chain(place.desc.iter().map(|l| (l, dh, 12.0, theme.text_dim)));
                for (line, h, size, color) in lines {
                    // A little over, so that a line that just fits isn't cut.
                    p.text(
                        line,
                        RectF::new(tx, ty, tw + 6.0, h),
                        size,
                        400,
                        false,
                        color,
                    );
                    ty += h;
                }
                let cr = RectF::new(
                    r.x + r.w - 18.0 - ctl_w,
                    r.y + (r.h - CTL_H) / 2.0,
                    ctl_w,
                    CTL_H,
                );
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
                    Ctl::Header | Ctl::Cards(..) => {}
                    Ctl::Note => {
                        if let Some(fold) = row.fold {
                            if hov(FOLD) {
                                p.fill_round_rect(r, 6.0, theme.hover.fade(0.6));
                            }
                            let g = if open_folds.contains(fold) {
                                '\u{E70E}'
                            } else {
                                '\u{E70D}'
                            };
                            p.glyph(g, cr, 11.0, theme.text_dim);
                            hits.push((r, Hit::Ctl(i, FOLD)));
                        }
                    }
                    Ctl::Toggle(on) => {
                        let tr = RectF::new(cr.x + cr.w - 44.0, cr.y + 5.0, 44.0, 20.0);
                        let label = if *on { "On" } else { "Off" };
                        p.text(
                            label,
                            RectF::new(cr.x, cr.y, cr.w - 52.0, cr.h),
                            13.0,
                            400,
                            false,
                            theme.text,
                        );
                        draw_switch(p, tr, *on, hov(0), &theme);
                        hits.push((cr, Hit::Ctl(i, 0)));
                    }
                    Ctl::Choice(options, cur) if place.list => {
                        p.fill_round_rect(cr, 5.0, if hov(PICK) { theme.hover } else { field });
                        let label = options
                            .iter()
                            .find(|(v, _)| v == cur)
                            .map_or(cur, |(_, l)| l);
                        p.text(
                            label,
                            RectF::new(cr.x + 12.0, cr.y, cr.w - 40.0, cr.h),
                            13.0,
                            400,
                            false,
                            theme.text,
                        );
                        p.glyph(
                            '\u{E70D}',
                            RectF::new(cr.x + cr.w - 30.0, cr.y, 24.0, cr.h),
                            10.0,
                            theme.text_dim,
                        );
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
                                p.fill_round_rect(
                                    br,
                                    5.0,
                                    if hov(k as i32) { theme.hover } else { field },
                                );
                            }
                            p.text(
                                label,
                                br,
                                13.0,
                                400,
                                true,
                                if selected {
                                    theme.on_accent
                                } else {
                                    theme.text
                                },
                            );
                            hits.push((br, Hit::Ctl(i, k as i32)));
                        }
                    }
                    Ctl::Number { value, unit } => {
                        let Act::Number(path, range, _) = &row.act else {
                            continue;
                        };
                        let value = match sliding {
                            Some(s) if s.path == *path => s.value,
                            _ => *value,
                        };
                        let (lo, hi) = (*range.start(), *range.end());
                        let part = (value - lo) as f32 / (hi - lo).max(1) as f32;
                        let sr = RectF::new(cr.x, cr.y, SLIDER_W, cr.h);
                        let x = sr.x + KNOB + part.clamp(0.0, 1.0) * (sr.w - 2.0 * KNOB);
                        let mid = sr.y + sr.h / 2.0;
                        let track = RectF::new(sr.x, mid - 2.0, sr.w, 4.0);
                        p.fill_round_rect(track, 2.0, theme.text_dim.fade(0.4));
                        p.fill_round_rect(
                            RectF::new(sr.x, mid - 2.0, x - sr.x, 4.0),
                            2.0,
                            theme.accent,
                        );
                        let held = sliding.as_ref().is_some_and(|s| s.held == Some(i));
                        p.fill_circle(x, mid, KNOB, card);
                        p.fill_circle(
                            x,
                            mid,
                            if held || hov(SLIDE) { 7.0 } else { 6.0 },
                            theme.accent,
                        );
                        hits.push((sr, Hit::Ctl(i, SLIDE)));
                        let br = RectF::new(cr.x + cr.w - NUMBER_W, cr.y, NUMBER_W, cr.h);
                        p.fill_round_rect(br, 5.0, if hov(TYPE) { theme.hover } else { field });
                        let text = format!("{value} {unit}");
                        p.text(text.trim_end(), br, 13.0, 400, true, theme.text);
                        hits.push((br, Hit::Ctl(i, TYPE)));
                    }
                    Ctl::Hotkey(text) => {
                        let br = RectF::new(cr.x, cr.y, cr.w - 36.0, cr.h);
                        let rec = recording.is_some()
                            && matches!(&row.act, Act::Hotkey(k) if recording.as_deref() == Some(k.as_str()));
                        if rec {
                            p.stroke_round_rect(br, 5.0, theme.accent, 2.0);
                        } else {
                            p.fill_round_rect(br, 5.0, if hov(0) { theme.hover } else { field });
                        }
                        let shown = if text.is_empty() {
                            "Off"
                        } else {
                            text.as_str()
                        };
                        p.text(
                            shown,
                            br,
                            13.0,
                            if rec { 400 } else { 600 },
                            true,
                            if text.is_empty() {
                                theme.text_dim
                            } else {
                                theme.text
                            },
                        );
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
                            let z = RectF::new(
                                pv.x + 3.0 + f.0 * (pv.w - 6.0),
                                pv.y + 3.0 + f.1 * (pv.h - 6.0),
                                f.2 * (pv.w - 6.0),
                                f.3 * (pv.h - 6.0),
                            )
                            .inset(1.5, 1.5);
                            p.fill_round_rect(z, 2.0, theme.accent.with_alpha(0.55));
                        }
                        draw_buttons(&ZONE_BUTTONS, pv.x + pv.w + 10.0, 24.0);
                    }
                }
            }
            if let Some(r) = focus
                .filter(|f| matches!(f, Hit::Ctl(..)))
                .and_then(|f| ring(f, rows, &hits))
            {
                p.stroke_round_rect(r.inset(-3.0, -3.0), 7.0, theme.text, 2.0);
            }
            p.pop_clip();
            if let Some((text, undo)) = said {
                let bw = if undo { measure("Undo") + 28.0 } else { 0.0 };
                let tw = (measure(text) + 8.0).min(cw - 36.0 - bw);
                let sw = tw + bw + if undo { 30.0 } else { 32.0 };
                let sr = RectF::new(cx + (cw - sw) / 2.0, h - 58.0, sw, 42.0);
                let back = shade((0x3A3A3A, 1.0), (0xFFFFFF, 1.0));
                p.fill_round_rect(sr, 8.0, back);
                p.stroke_round_rect(sr, 8.0, theme.text_dim.fade(0.5), 1.0);
                p.text(
                    text,
                    RectF::new(sr.x + 16.0, sr.y, tw, sr.h),
                    13.0,
                    400,
                    false,
                    theme.text,
                );
                hits.push((sr, Hit::Said));
                if undo {
                    let br = RectF::new(sr.x + sr.w - bw - 8.0, sr.y + 6.0, bw, 30.0);
                    let c = if hover == Some(Hit::Undo) {
                        theme.hover
                    } else {
                        field
                    };
                    p.fill_round_rect(br, 5.0, c);
                    p.text("Undo", br, 13.0, 600, true, theme.text);
                    hits.push((br, Hit::Undo));
                    if focus == Some(Hit::Undo) {
                        p.stroke_round_rect(br.inset(-2.0, -2.0), 6.0, theme.text, 2.0);
                    }
                }
            }
            bar.set(
                RectF::new(w - 14.0, 4.0, 14.0, h - 8.0),
                scroll,
                h,
                content_h,
            );
            bar.draw(p, &theme);
        }
        self.bar = bar;
        self.hits = hits;
    }
}
