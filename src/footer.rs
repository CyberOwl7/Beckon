//! The row of small icons at the bottom of the start menu and the cursor menu
//! (lock, sleep, sign out, restart, shut down, settings, quit), and the
//! multi-press confirmation that guards the risky ones.

use std::cell::Cell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::render::{Painter, RectF};
use crate::theme::Theme;

/// Presses closer together than this count as one (a double-click is one press).
const DEBOUNCE: Duration = Duration::from_millis(300);
/// An armed action disarms after this long without a press.
const LAPSE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Lock,
    Sleep,
    SignOut,
    Restart,
    ShutDown,
    Settings,
    WindowsSettings,
    Quit,
}

pub const ALL: [(Item, &str); 8] = [
    (Item::Lock, "lock"),
    (Item::Sleep, "sleep"),
    (Item::SignOut, "sign_out"),
    (Item::Restart, "restart"),
    (Item::ShutDown, "shut_down"),
    (Item::Settings, "settings"),
    (Item::WindowsSettings, "windows_settings"),
    (Item::Quit, "quit"),
];

impl Item {
    pub fn from_name(name: &str) -> Option<Item> {
        ALL.iter().find(|(_, n)| *n == name).map(|(i, _)| *i)
    }

    pub fn glyph(self) -> char {
        match self {
            Item::Lock => '\u{E72E}',
            Item::Sleep => '\u{E708}',
            Item::SignOut => '\u{F3B1}',
            Item::Restart => '\u{E777}',
            Item::ShutDown => '\u{E7E8}',
            Item::Settings => '\u{E771}',
            Item::WindowsSettings => '\u{E713}',
            Item::Quit => '\u{E711}',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Item::Lock => "Lock",
            Item::Sleep => "Sleep",
            Item::SignOut => "Sign out",
            Item::Restart => "Restart",
            Item::ShutDown => "Shut down",
            Item::Settings => "Beckon settings",
            Item::WindowsSettings => "Windows Settings",
            Item::Quit => "Quit Beckon",
        }
    }

    /// Needs the confirming presses.
    pub fn risky(self) -> bool {
        matches!(
            self,
            Item::Lock | Item::SignOut | Item::Restart | Item::ShutDown | Item::Quit
        )
    }

    /// Runs the item. Call after the popup it came from has closed.
    pub fn run(self, main: HWND) {
        match self {
            Item::Lock => unsafe {
                let _ = windows::Win32::System::Shutdown::LockWorkStation();
            },
            Item::Sleep => crate::system::sleep(),
            Item::SignOut => crate::system::sign_out(),
            Item::Restart => crate::system::restart(),
            Item::ShutDown => crate::system::shut_down(),
            Item::Settings => crate::app::open_settings(main),
            Item::WindowsSettings => crate::apps::open("ms-settings:"),
            Item::Quit => unsafe {
                let _ = PostMessageW(Some(main), crate::app::WM_BECKON_QUIT, WPARAM(0), LPARAM(0));
            },
        }
    }
}

/// The configured items, in order.
pub fn items(names: &[String]) -> Vec<Item> {
    names.iter().filter_map(|n| Item::from_name(n)).collect()
}

thread_local! {
    static PRESSES: Cell<u32> = const { Cell::new(3) };
}

pub fn set_presses(n: u32) {
    PRESSES.with(|p| p.set(n.clamp(1, 5)));
}

/// Counts presses on risky actions. One per popup.
#[derive(Default)]
pub struct Confirm {
    armed: Option<(u32, u32, Instant)>,
}

pub enum Press {
    /// Go ahead.
    Run,
    /// Waiting for more presses.
    Armed,
    /// Too soon after the last press (part of a double-click).
    Ignored,
}

impl Confirm {
    /// Registers a press on action `key`. Actions that aren't risky pass `risky` false and run at once.
    pub fn press(&mut self, key: u32, risky: bool) -> Press {
        let needed = if risky { PRESSES.with(|p| p.get()) } else { 1 };
        let now = Instant::now();
        let (count, last) = match self.armed {
            Some((k, n, t)) if k == key && now.duration_since(t) < LAPSE => {
                if now.duration_since(t) < DEBOUNCE {
                    return Press::Ignored;
                }
                (n + 1, now)
            }
            _ => (1, now),
        };
        if count >= needed {
            self.armed = None;
            Press::Run
        } else {
            self.armed = Some((key, count, last));
            Press::Armed
        }
    }

    /// Presses still needed for `key`, if it is armed and has not lapsed.
    pub fn remaining(&self, key: u32) -> Option<u32> {
        let needed = PRESSES.with(|p| p.get());
        self.armed
            .filter(|(k, _, t)| *k == key && t.elapsed() < LAPSE)
            .map(|(_, n, _)| needed.saturating_sub(n))
    }

    pub fn clear(&mut self) {
        self.armed = None;
    }
}

/// "Press twice more to restart" and friends.
pub fn prompt(label: &str, remaining: u32) -> String {
    let times = match remaining {
        1 => "once more".to_string(),
        2 => "twice more".to_string(),
        n => format!("{n} more times"),
    };
    format!("Press {times} to {}", label.to_lowercase())
}

/// Key for an item in a `Confirm`.
pub fn key(item: Item) -> u32 {
    item as u32 + 1000
}

/// Draws the icons right-aligned in `area`, with the hovered label or the
/// confirmation prompt to their left. Returns each icon's rect.
pub fn draw(
    p: &Painter,
    area: RectF,
    items: &[Item],
    hover: Option<Item>,
    confirm: &Confirm,
    theme: &Theme,
    label_from: f32,
) -> Vec<(RectF, Item)> {
    let cell = (area.h - 8.0).clamp(26.0, 36.0);
    let mut x = area.x + area.w - items.len() as f32 * (cell + 2.0);
    let y = area.y + (area.h - cell) / 2.0;
    let mut out = Vec::new();
    let mut label: Option<(String, bool)> = None;
    for &it in items {
        let r = RectF::new(x, y, cell, cell);
        x += cell + 2.0;
        let armed = confirm.remaining(key(it));
        match armed {
            Some(1) => p.fill_round_rect(r, 6.0, crate::render::Rgba::hex(0xC42B1C, 0.9)),
            Some(_) => p.fill_round_rect(r, 6.0, theme.accent.with_alpha(0.35)),
            None if hover == Some(it) => p.fill_round_rect(r, 6.0, theme.hover),
            None => {}
        }
        p.glyph(it.glyph(), r, 13.0, theme.text);
        if let Some(n) = armed {
            label = Some((prompt(it.label(), n), true));
        } else if hover == Some(it) && label.is_none() {
            label = Some((it.label().to_string(), false));
        }
        out.push((r, it));
    }
    if let Some((text, strong)) = label {
        let left = area.x + area.w - items.len() as f32 * (cell + 2.0) - 8.0;
        let lr = RectF::new(label_from, area.y, (left - label_from).max(0.0), area.h);
        p.text(
            &text,
            lr,
            12.0,
            if strong { 600 } else { 400 },
            false,
            if strong { theme.text } else { theme.text_dim },
        );
    }
    out
}

/// Whether `draw` will show a label (so callers can keep that space clear).
pub fn has_label(items: &[Item], hover: Option<Item>, confirm: &Confirm) -> bool {
    items
        .iter()
        .any(|it| confirm.remaining(key(*it)).is_some() || hover == Some(*it))
}
