//! The row of small icons at the bottom of the start menu and the cursor menu
//! (lock, sleep, sign out, restart, shut down, settings, quit), the ☰ pop-up
//! beside it, and the multi-press confirmation that guards the risky ones.
//! Every item can go on the row, in the pop-up, in both or nowhere.

use std::cell::Cell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, PostMessageW, WM_COMMAND};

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
    Notes,
    Mixer,
    TaskManager,
    Explorer,
    ShowDesktop,
}

pub const ALL: [(Item, &str); 13] = [
    (Item::Lock, "lock"),
    (Item::Sleep, "sleep"),
    (Item::SignOut, "sign_out"),
    (Item::Restart, "restart"),
    (Item::ShutDown, "shut_down"),
    (Item::Settings, "settings"),
    (Item::WindowsSettings, "windows_settings"),
    (Item::Quit, "quit"),
    (Item::Notes, "notes"),
    (Item::Mixer, "mixer"),
    (Item::TaskManager, "task_manager"),
    (Item::Explorer, "explorer"),
    (Item::ShowDesktop, "show_desktop"),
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
            Item::Settings => crate::gear::GLYPH,
            Item::WindowsSettings => '\u{E713}',
            Item::Quit => '\u{E711}',
            Item::Notes => '\u{E70B}',
            Item::Mixer => '\u{E9E9}',
            Item::TaskManager => '\u{E9D9}',
            Item::Explorer => '\u{EC50}',
            Item::ShowDesktop => '\u{E7F4}',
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
            Item::Notes => "Quick notes",
            Item::Mixer => "Volume mixer",
            Item::TaskManager => "Task Manager",
            Item::Explorer => "File Explorer",
            Item::ShowDesktop => "Show desktop",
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
            Item::Lock => crate::system::lock(),
            Item::Sleep => crate::system::sleep(),
            Item::SignOut => crate::system::sign_out(),
            Item::Restart => crate::system::restart(),
            Item::ShutDown => crate::system::shut_down(),
            Item::Settings => crate::app::open_settings(main),
            Item::WindowsSettings => crate::apps::open("ms-settings:"),
            Item::Quit => crate::system::quit(main),
            Item::Notes => post_action(main, crate::app::Action::Notes, 0),
            Item::Mixer => {
                // The mixer opens at the pointer.
                let mut p = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut p);
                }
                crate::app::post_action(main, crate::app::Action::Mixer, p);
            }
            Item::TaskManager => crate::apps::open("taskmgr.exe"),
            Item::Explorer => crate::apps::open("explorer.exe"),
            Item::ShowDesktop if crate::shell::active() => crate::shellkeys::toggle_desktop(),
            Item::ShowDesktop => {
                // The classic "minimize all" command of the (hidden) Explorer taskbar.
                if let Some(tray) = crate::taskbar::taskbar_windows().first() {
                    unsafe {
                        let _ = PostMessageW(Some(*tray), WM_COMMAND, WPARAM(419), LPARAM(0));
                    }
                }
            }
        }
    }
}

fn post_action(main: HWND, a: crate::app::Action, l: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(main),
            crate::app::WM_BECKON_ACTION,
            WPARAM(a.to_wparam()),
            LPARAM(l),
        );
    }
}

/// Shows the ☰ pop-up with `items` above `at`. Returns the picked item.
pub fn popup(items: &[Item], theme: Theme, at: POINT) -> Option<Item> {
    use crate::popup::Item as P;
    let list: Vec<P> = items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let p = P::new(i + 1, it.label()).icon(it.glyph());
            if it.risky() {
                p.danger()
            } else {
                p
            }
        })
        .collect();
    crate::popup::show_at(list, theme, at)
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| items.get(i).copied())
}

/// The configured items, in order.
pub fn items(names: &[String]) -> Vec<Item> {
    names.iter().filter_map(|n| Item::from_name(n)).collect()
}

/// The item that always stays on the row or in the ☰ menu: the way back to Settings.
pub const KEEP: &str = "settings";

/// The bottom row and the ☰ list as configured, with Beckon settings added to
/// the ☰ list when it is in neither (so a menu can't lose every way back).
pub fn lists(f: &crate::config::Footer) -> (Vec<String>, Vec<String>) {
    let row = f.items.clone();
    let mut popup = f.popup.clone();
    if !row.iter().chain(popup.iter()).any(|n| n == KEEP) {
        popup.push(KEEP.to_string());
    }
    (row, popup)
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

    /// The item waiting for more presses, and how many.
    fn waiting(&self) -> Option<(Item, u32)> {
        ALL.iter()
            .find_map(|(it, _)| self.remaining(key(*it)).map(|n| (*it, n)))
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

/// Glyph of the ☰ button that opens the pop-up.
pub const MENU_GLYPH: char = '\u{E700}';

/// Draws the icons right-aligned in `area`, with the hovered label or the
/// confirmation prompt to their left. With `menu` (Some(hovered)), a ☰ button
/// comes first in the group; its rect is returned too. Returns each icon's rect.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    p: &Painter,
    area: RectF,
    items: &[Item],
    hover: Option<Item>,
    confirm: &Confirm,
    theme: &Theme,
    label_from: f32,
    menu: Option<bool>,
) -> (Vec<(RectF, Item)>, Option<RectF>) {
    let cell = (area.h - 8.0).clamp(26.0, 36.0);
    let cells = items.len() + usize::from(menu.is_some());
    let group_x = area.x + area.w - cells as f32 * (cell + 2.0);
    let mut x = group_x;
    let y = area.y + (area.h - cell) / 2.0;
    let mut out = Vec::new();
    let mut menu_rect = None;
    let mut label: Option<(String, bool)> = None;
    if let Some(hovered) = menu {
        let r = RectF::new(x, y, cell, cell);
        x += cell + 2.0;
        if hovered {
            p.fill_round_rect(r, 6.0, theme.hover);
            label = Some(("More".to_string(), false));
        }
        p.glyph(MENU_GLYPH, r, 14.0, theme.text);
        menu_rect = Some(r);
    }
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
        } else if hover == Some(it) && !label.as_ref().is_some_and(|l| l.1) {
            label = Some((it.label().to_string(), false));
        }
        out.push((r, it));
    }
    // Picked in the ☰ pop-up, and not on the row to show it there.
    if let Some((it, n)) = confirm.waiting().filter(|(it, _)| !items.contains(it)) {
        label = Some((prompt(it.label(), n), true));
    }
    if let Some((text, strong)) = label {
        let left = group_x - 8.0;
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
    (out, menu_rect)
}

/// Whether `draw` will show a label (so callers can keep that space clear).
pub fn has_label(items: &[Item], hover: Option<Item>, confirm: &Confirm, menu_hover: bool) -> bool {
    menu_hover || confirm.waiting().is_some() || items.iter().any(|it| hover == Some(*it))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_what_waits_for_more_presses() {
        let mut c = Confirm::default();
        assert!(c.waiting().is_none());
        assert!(matches!(c.press(key(Item::Restart), true), Press::Armed));
        assert_eq!(c.waiting(), Some((Item::Restart, 2)));
        c.clear();
        assert!(c.waiting().is_none());
    }
}
