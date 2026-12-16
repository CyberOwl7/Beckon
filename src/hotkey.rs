//! Global hotkeys via RegisterHotKey (no keyboard hook needed).

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::app::Action;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub mods: u32,
    pub vk: u32,
}

/// Parses text like "Ctrl+Alt+Shift+B" or "Alt+`".
pub fn parse(text: &str) -> Result<Chord, String> {
    let mut mods = 0u32;
    let mut key: Option<u32> = None;
    for raw in text.split('+') {
        let part = raw.trim();
        if part.is_empty() {
            return Err(format!("\"{text}\" has an empty part"));
        }
        let lower = part.to_ascii_lowercase();
        let m = match lower.as_str() {
            "ctrl" | "control" => Some(MOD_CONTROL.0),
            "alt" => Some(MOD_ALT.0),
            "shift" => Some(MOD_SHIFT.0),
            "win" | "super" | "meta" => Some(MOD_WIN.0),
            _ => None,
        };
        if let Some(m) = m {
            mods |= m;
            continue;
        }
        if key.is_some() {
            return Err(format!("\"{text}\" has more than one key"));
        }
        key = Some(
            vk_from_name(&lower).ok_or_else(|| format!("unknown key \"{part}\" in \"{text}\""))?,
        );
    }
    let vk = key.ok_or_else(|| format!("\"{text}\" has no key"))?;
    if mods == 0 {
        return Err(format!(
            "\"{text}\" needs at least one of Ctrl, Alt, Shift or Win"
        ));
    }
    Ok(Chord { mods, vk })
}

fn vk_from_name(name: &str) -> Option<u32> {
    let b = name.as_bytes();
    if b.len() == 1 {
        let c = b[0];
        return match c {
            b'a'..=b'z' => Some((c - b'a' + b'A') as u32),
            b'0'..=b'9' => Some(c as u32),
            b'`' => Some(VK_OEM_3.0 as u32),
            b'-' => Some(VK_OEM_MINUS.0 as u32),
            b'=' => Some(VK_OEM_PLUS.0 as u32),
            b'[' => Some(VK_OEM_4.0 as u32),
            b']' => Some(VK_OEM_6.0 as u32),
            b';' => Some(VK_OEM_1.0 as u32),
            b'\'' => Some(VK_OEM_7.0 as u32),
            b',' => Some(VK_OEM_COMMA.0 as u32),
            b'.' => Some(VK_OEM_PERIOD.0 as u32),
            b'/' => Some(VK_OEM_2.0 as u32),
            b'\\' => Some(VK_OEM_5.0 as u32),
            _ => None,
        };
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(VK_F1.0 as u32 + n - 1);
        }
    }
    let vk = match name {
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "enter" | "return" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "backtick" | "grave" | "tilde" => VK_OEM_3,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "insert" | "ins" => VK_INSERT,
        "delete" | "del" => VK_DELETE,
        "backspace" => VK_BACK,
        "pause" => VK_PAUSE,
        _ => return None,
    };
    Some(vk.0 as u32)
}

/// Registered hotkeys; ids are indexes into `actions`.
#[derive(Default)]
pub struct Hotkeys {
    actions: Vec<Action>,
}

impl Hotkeys {
    /// Registers every non-empty hotkey. Failures (bad text, combo owned by another app) are
    /// logged and returned so they can be shown to the user, but never stop Beckon.
    pub fn register(hwnd: HWND, list: &[(Action, &str)]) -> (Hotkeys, Vec<String>) {
        let mut hk = Hotkeys::default();
        let mut problems = Vec::new();
        for (action, text) in list {
            if text.trim().is_empty() {
                continue;
            }
            let chord = match parse(text) {
                Ok(c) => c,
                Err(e) => {
                    problems.push(e);
                    continue;
                }
            };
            let id = hk.actions.len() as i32 + 1;
            let ok = unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    id,
                    HOT_KEY_MODIFIERS(chord.mods | MOD_NOREPEAT.0),
                    chord.vk,
                )
            };
            match ok {
                Ok(()) => {
                    hk.actions.push(*action);
                    tracing::info!("hotkey {text} -> {action:?}");
                }
                Err(e) => {
                    // Keep the slot so ids stay aligned with indexes.
                    hk.actions.push(Action::None);
                    problems.push(format!("{text} is already used by another app ({e})"));
                }
            }
        }
        for p in &problems {
            tracing::warn!("hotkey problem: {p}");
        }
        (hk, problems)
    }

    pub fn action_for(&self, id: i32) -> Action {
        self.actions
            .get((id - 1) as usize)
            .copied()
            .unwrap_or(Action::None)
    }

    pub fn unregister(&mut self, hwnd: HWND) {
        for i in 0..self.actions.len() {
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), i as i32 + 1);
            }
        }
        self.actions.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_chords() {
        let c = parse("Alt+Shift+W").unwrap();
        assert_eq!(c.mods, MOD_ALT.0 | MOD_SHIFT.0);
        assert_eq!(c.vk, 'W' as u32);
        assert_eq!(parse("alt+`").unwrap().vk, VK_OEM_3.0 as u32);
        assert_eq!(parse("Ctrl + F12").unwrap().vk, VK_F12.0 as u32);
    }

    #[test]
    fn rejects_bad_chords() {
        assert!(parse("W").is_err());
        assert!(parse("Alt+").is_err());
        assert!(parse("Alt+W+Q").is_err());
        assert!(parse("Alt+Nope").is_err());
    }
}
