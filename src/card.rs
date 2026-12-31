//! A small card with a question or a message from Beckon itself, above the
//! bar on the main monitor. It stays until it is answered, and doesn't take
//! the focus from what you are doing.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::{Lines, RectF};
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Card";
const W: f32 = 380.0;
const PAD: f32 = 16.0;
const BUTTON_H: f32 = 32.0;
const GAP: f32 = 8.0;

struct Card {
    popup: Popup,
    up: bool,
    title: String,
    lines: Lines,
    /// The first one is the main one.
    buttons: Vec<&'static str>,
    answer: Option<fn(Option<usize>)>,
    hover: Option<Hit>,
    down: Option<Hit>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Button(usize),
    Close,
}

thread_local! {
    static CARD: RefCell<Option<Card>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Card) -> R) -> Option<R> {
    CARD.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

fn line_h() -> f32 {
    17.0 * crate::render::text_scale().max(1.0)
}

fn title_h() -> f32 {
    22.0 * crate::render::text_scale().max(1.0)
}

fn height(lines: usize) -> f32 {
    PAD + title_h() + 4.0 + lines as f32 * line_h() + 14.0 + BUTTON_H + PAD
}

fn close_rect() -> RectF {
    RectF::new(W - 38.0, 8.0, 28.0, 24.0)
}

/// Side by side over the whole width.
fn button_rect(i: usize, of: usize, tall: f32) -> RectF {
    let n = of.max(1) as f32;
    let w = (W - 2.0 * PAD - (n - 1.0) * GAP) / n;
    RectF::new(
        PAD + i as f32 * (w + GAP),
        tall - PAD - BUTTON_H,
        w,
        BUTTON_H,
    )
}

fn hit(x: f32, y: f32, buttons: usize, tall: f32) -> Option<Hit> {
    if close_rect().contains(x, y) {
        return Some(Hit::Close);
    }
    (0..buttons)
        .find(|i| button_rect(*i, buttons, tall).contains(x, y))
        .map(Hit::Button)
}

/// Shows a card. `answer` gets the button's index, or None for the X. False
/// if it could not be shown, or another one is up.
pub fn show(title: &str, text: &str, buttons: &[&'static str], answer: fn(Option<usize>)) -> bool {
    if with(|c| c.up) == Some(true) {
        return false;
    }
    let theme = Theme::current(crate::bar::theme_mode(), false);
    if with(|_| ()).is_none() {
        let Some(popup) = Popup::create(CLASS, Some(wndproc), WS_EX_NOACTIVATE, theme) else {
            return false;
        };
        CARD.with(|c| {
            *c.borrow_mut() = Some(Card {
                popup,
                up: false,
                title: String::new(),
                lines: [].into(),
                buttons: Vec::new(),
                answer: None,
                hover: None,
                down: None,
            })
        });
    }
    let (_, work, dpi) = crate::monitors::at(POINT { x: 0, y: 0 });
    let s = dpi as f32 / 96.0;
    let lines = crate::render::wrap(text, 12.5, 400, W - 2.0 * PAD, 6);
    let tall = height(lines.len());
    let (w, h) = ((W * s).round() as i32, (tall * s).round() as i32);
    let hwnd = with(|c| {
        c.popup.theme = theme;
        c.popup.dpi = dpi;
        c.popup.size = (w, h);
        c.title = title.into();
        c.lines = lines;
        c.buttons = buttons.to_vec();
        c.answer = Some(answer);
        c.up = true;
        (c.hover, c.down) = (None, None);
        c.popup.hwnd
    });
    let Some(hwnd) = hwnd else { return false };
    unsafe {
        let x = work.right - w - (16.0 * s).round() as i32;
        let y = work.bottom - (80.0 * s).round() as i32 - h;
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
    }
    paint();
    let motion = with(|c| c.popup.motion()).flatten();
    crate::panel::show(
        hwnd,
        SW_SHOWNOACTIVATE,
        motion,
        crate::panel::rise_up(s),
        crate::anim::PANEL_IN_MS,
    );
    true
}

fn done(which: Option<usize>) {
    let Some((hwnd, motion, answer)) = with(|c| {
        c.up = false;
        (c.popup.hwnd, c.popup.motion(), c.answer.take())
    }) else {
        return;
    };
    crate::panel::leave(hwnd, motion, crate::anim::POPUP_OUT_MS);
    crate::app::schedule_trim();
    if let Some(answer) = answer {
        answer(which);
    }
}

fn paint() {
    with(|c| {
        let theme = c.popup.theme;
        let dpi = c.popup.dpi;
        let tall = c.popup.size.1 as f32 / c.popup.scale();
        let (title, lines, buttons) = (c.title.clone(), c.lines.clone(), c.buttons.clone());
        let (hover, down) = (c.hover, c.down);
        let Some(surf) = c.popup.surface() else {
            return;
        };
        surf.draw(dpi as f32, |p| {
            let r = RectF::new(0.0, 0.0, W, tall);
            p.fill_round_rect(r, 10.0, trayui::panel(&theme));
            p.stroke_round_rect(r, 10.0, theme.bar_border, 1.0);
            p.text(
                &title,
                RectF::new(PAD, PAD - 2.0, W - 2.0 * PAD - 28.0, title_h()),
                14.0,
                600,
                false,
                theme.text,
            );
            let top = PAD + title_h() + 4.0;
            for (i, line) in lines.iter().enumerate() {
                p.text(
                    line,
                    RectF::new(PAD, top + i as f32 * line_h(), W - 2.0 * PAD, line_h()),
                    12.5,
                    400,
                    false,
                    theme.text_dim,
                );
            }
            let x = close_rect();
            if hover == Some(Hit::Close) {
                p.fill_round_rect(x, 6.0, theme.hover);
            }
            p.glyph('\u{E711}', x, 10.0, theme.text);
            for (i, label) in buttons.iter().enumerate() {
                let r = button_rect(i, buttons.len(), tall);
                let hot = hover == Some(Hit::Button(i));
                let fill = match (down == Some(Hit::Button(i)), hot) {
                    (true, true) => theme.pressed,
                    _ => theme.hover,
                };
                p.fill_round_rect(r, 6.0, fill);
                if hot {
                    p.fill_round_rect(r, 6.0, theme.hover);
                }
                if i == 0 && buttons.len() > 1 {
                    p.stroke_round_rect(r, 6.0, theme.accent, 1.0);
                }
                p.text(label, r, 13.0, 600, true, theme.text);
            }
        });
    });
}

fn at(c: &Card, lparam: LPARAM) -> Option<Hit> {
    let (x, y) = c.popup.dip(lparam);
    let tall = c.popup.size.1 as f32 / c.popup.scale();
    hit(x, y, c.buttons.len(), tall).filter(|_| c.up)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            crate::util::track_leave(hwnd);
            let changed = with(|c| {
                let now = at(c, lparam);
                std::mem::replace(&mut c.hover, now) != now
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|c| (c.hover, c.down) = (None, None));
            paint();
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            with(|c| c.down = at(c, lparam));
            paint();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let picked = with(|c| {
                let now = at(c, lparam);
                c.down.take().filter(|d| Some(*d) == now)
            });
            match picked.flatten() {
                Some(Hit::Button(i)) => done(Some(i)),
                Some(Hit::Close) => done(None),
                None => paint(),
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden card's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|c| c.popup.trim());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_land_on_the_buttons() {
        let tall = height(2);
        for i in 0..2 {
            let r = button_rect(i, 2, tall);
            assert_eq!(
                hit(r.x + r.w / 2.0, r.y + r.h / 2.0, 2, tall),
                Some(Hit::Button(i))
            );
        }
        assert_eq!(hit(W - 20.0, 20.0, 2, tall), Some(Hit::Close));
        assert_eq!(hit(20.0, 20.0, 2, tall), None);
        // Between the two: neither.
        assert_eq!(hit(W / 2.0, tall - PAD - 4.0, 2, tall), None);
    }
}
