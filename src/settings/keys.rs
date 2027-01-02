//! Hotkeys: their names, and recording one.

use super::*;

pub(super) fn key_name(vk: VIRTUAL_KEY) -> Option<String> {
    let v = vk.0;
    let s = match vk {
        _ if (0x41..=0x5A).contains(&v) || (0x30..=0x39).contains(&v) => {
            (v as u8 as char).to_string()
        }
        _ if (VK_F1.0..=VK_F24.0).contains(&v) => format!("F{}", v - VK_F1.0 + 1),
        VK_OEM_3 => "`".into(),
        VK_OEM_MINUS => "-".into(),
        VK_OEM_PLUS => "=".into(),
        VK_OEM_4 => "[".into(),
        VK_OEM_6 => "]".into(),
        VK_OEM_1 => ";".into(),
        VK_OEM_7 => "'".into(),
        VK_OEM_COMMA => ",".into(),
        VK_OEM_PERIOD => ".".into(),
        VK_OEM_2 => "/".into(),
        VK_OEM_5 => "\\".into(),
        VK_SPACE => "Space".into(),
        VK_TAB => "Tab".into(),
        VK_RETURN => "Enter".into(),
        VK_ESCAPE => "Esc".into(),
        VK_UP => "Up".into(),
        VK_DOWN => "Down".into(),
        VK_LEFT => "Left".into(),
        VK_RIGHT => "Right".into(),
        VK_HOME => "Home".into(),
        VK_END => "End".into(),
        VK_PRIOR => "PageUp".into(),
        VK_NEXT => "PageDown".into(),
        VK_INSERT => "Insert".into(),
        VK_DELETE => "Delete".into(),
        VK_BACK => "Backspace".into(),
        VK_PAUSE => "Pause".into(),
        _ => return None,
    };
    Some(s)
}

pub(super) fn is_modifier(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

pub(super) fn down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

pub(super) const HOTKEYS: [(&str, &str, &str); 10] = [
    (
        "menu",
        "Cursor menu",
        "Everything: windows, apps, quick settings",
    ),
    ("windows", "Open windows", "Switch between open windows"),
    (
        "quick_settings",
        "Quick settings",
        "Volume, brightness, media, power",
    ),
    ("apps", "Apps", "Search and start apps"),
    ("layout", "Layout", "Snap the active window"),
    (
        "zone_editor",
        "Zone editor",
        "Edit the zones of the monitor under the pointer",
    ),
    (
        "mixer",
        "Volume mixer",
        "Every device and app, with its own volume",
    ),
    (
        "clipboard",
        "Clipboard history",
        "Recent copies and pinned snippets, at the pointer",
    ),
    (
        "notes",
        "Quick notes",
        "A note you can jot in, at the pointer",
    ),
    (
        "escape_hatch",
        "Escape hatch",
        "Brings back the Windows taskbar and pauses Beckon; press again to resume",
    ),
];

pub(super) fn hotkey_value(cfg: &Config, key: &str) -> String {
    if let Some(name) = key.strip_prefix("profile:") {
        return crate::profiles::find(name)
            .map(|p| p.hotkey)
            .unwrap_or_default();
    }
    let h = &cfg.hotkeys;
    match key {
        "menu" => &h.menu,
        "windows" => &h.windows,
        "quick_settings" => &h.quick_settings,
        "apps" => &h.apps,
        "layout" => &h.layout,
        "zone_editor" => &h.zone_editor,
        "mixer" => &h.mixer,
        "clipboard" => &h.clipboard,
        "notes" => &h.notes,
        _ => &h.escape_hatch,
    }
    .clone()
}

/// A key pressed while recording a hotkey. Returns true if it was used.
pub(super) fn record_key(vk: VIRTUAL_KEY) -> bool {
    let Some((key, cfg, hwnd)) =
        with_settings(|s| s.recording.clone().map(|k| (k, s.cfg.clone(), s.hwnd))).flatten()
    else {
        return false;
    };
    if is_modifier(vk) {
        return true;
    }
    let (ctrl, alt, shift, win) = (
        down(VK_CONTROL),
        down(VK_MENU),
        down(VK_SHIFT),
        down(VK_LWIN) || down(VK_RWIN),
    );
    let plain = !(ctrl || alt || shift || win);
    if plain && vk == VK_ESCAPE {
        with_settings(|s| s.recording = None);
        return true;
    }
    if plain && vk == VK_BACK {
        set_hotkey(&key, "");
        with_settings(|s| {
            s.recording = None;
            s.reload();
        });
        return true;
    }
    let Some(name) = key_name(vk) else {
        return true;
    };
    if plain {
        with_settings(|s| {
            s.hotkey_warn = Some((key.clone(), "Add Ctrl, Alt, Shift or Win".into()))
        });
        return true;
    }
    let mut text = String::new();
    for (on, m) in [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (win, "Win")] {
        if on {
            text.push_str(m);
            text.push('+');
        }
    }
    text.push_str(&name);
    // Is it free? Beckon's own shortcuts are registered already, so only probe new ones.
    let ours = HOTKEYS
        .iter()
        .any(|(k, _, _)| hotkey_value(&cfg, k).eq_ignore_ascii_case(&text));
    let mut warn = None;
    if ours && !hotkey_value(&cfg, &key).eq_ignore_ascii_case(&text) {
        warn = Some("Beckon already uses this shortcut".to_string());
    } else if !ours {
        if let Ok(chord) = crate::hotkey::parse(&text) {
            let mods = HOT_KEY_MODIFIERS(chord.mods) | MOD_NOREPEAT;
            unsafe {
                if RegisterHotKey(Some(hwnd), HOTKEY_PROBE_ID, mods, chord.vk).is_ok() {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_PROBE_ID);
                } else {
                    warn = Some("Another app already uses this shortcut".to_string());
                }
            }
        }
    }
    match warn {
        Some(w) => {
            with_settings(|s| s.hotkey_warn = Some((key, format!("{text}: {w}"))));
        }
        None => {
            set_hotkey(&key, &text);
            with_settings(|s| {
                s.recording = None;
                s.hotkey_warn = None;
                s.reload();
            });
        }
    }
    true
}

/// Saves a recorded hotkey: Beckon's own in config.toml, a profile's in its file.
pub(super) fn set_hotkey(key: &str, text: &str) {
    match key.strip_prefix("profile:") {
        Some(name) => crate::profiles::set_hotkey(name, text),
        None => write_value(&path(&["hotkeys", key]), Some(text.into())),
    }
}
