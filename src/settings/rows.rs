//! The rows of the settings pages: how they are made, and the words they are
//! found by.

use super::*;

/// Whether a word on one of the row's buttons starts with `typed` (lower
/// case). Not just any part of it: "name" isn't about every "Rename".
pub(super) fn on_button(r: &Row, typed: &str) -> bool {
    let Ctl::Buttons(labels) = &r.ctl else {
        return false;
    };
    let mut words = labels.iter().flat_map(|l| l.split_whitespace());
    words.any(|w| w.to_lowercase().starts_with(typed))
}

/// Extra words a setting can be found by (its config key and common names).
pub(super) fn keywords(r: &Row) -> String {
    let mut k = match &r.act {
        Act::Set(p) | Act::Number(p, ..) => p.join(" ").replace('_', " "),
        Act::PickMonitor | Act::MonitorMode(_) | Act::MonitorReset(_) => {
            "per monitor display screen layout".into()
        }
        Act::Hotkey(k) => format!("{k} shortcut keyboard"),
        Act::Picture(_) => "background picture desktop image per monitor".into(),
        _ => String::new(),
    };
    let t = r.title.to_lowercase();
    for (has, extra) in [
        ("hide", "autohide auto-hide"),
        ("height", "size tall"),
        ("icon", "size big small scale"),
        ("width", "size wide ultrawide"),
        ("theme", "dark light mode color colour"),
        ("blur", "acrylic transparency translucent"),
        ("hotkey", "shortcut keyboard"),
        ("preview", "thumbnail"),
        ("clock", "time date"),
        ("tray", "notification area system icons"),
        ("pin", "pinned shortcut"),
        ("monitor", "display screen"),
        ("full-screen", "fullscreen game gaming"),
        (
            "quiet",
            "efficiency mode ecoqos priority background game gaming performance",
        ),
        ("volume", "sound audio"),
        (
            "report a problem",
            "debug diagnostics bug log troubleshoot support crash",
        ),
        (
            "sign-in",
            "startup autostart boot login log-in tray minimize",
        ),
        ("accent", "custom theme color colour wallpaper highlight"),
        ("wallpaper", "background picture desktop image"),
        ("desktop icons", "files shortcuts folders recycle bin"),
        ("animation", "motion smooth slide fade effects speed reduce"),
        ("colour", "color hex accent theme"),
        (
            "translucen",
            "transparency transparent blur acrylic glass theme",
        ),
    ] {
        if t.contains(has) {
            k.push(' ');
            k.push_str(extra);
        }
    }
    k
}

pub(super) fn row(title: &str, desc: &str, ctl: Ctl, act: Act) -> Row {
    Row {
        title: title.into(),
        desc: desc.into(),
        ctl,
        act,
        fold: None,
        inside: None,
    }
}

/// Rows that fold away under the last one, which gets an arrow for it.
pub(super) fn fold(r: &mut Vec<Row>, name: &'static str, rows: impl FnOnce(&mut Vec<Row>)) {
    if let Some(head) = r.last_mut() {
        head.fold = Some(name);
    }
    let from = r.len();
    rows(r);
    for row in &mut r[from..] {
        row.inside = Some(name);
    }
}

impl Row {
    /// How far it is set in.
    pub(super) fn indent(&self) -> f32 {
        match (self.inside, &self.act) {
            (None, _) => 0.0,
            // What is in a group of pins.
            (_, Act::GroupItem(..) | Act::GroupAdd(_)) => INDENT * 2.0,
            _ => INDENT,
        }
    }

    /// Where the keyboard stops on this row, if it does.
    pub(super) fn stop(&self) -> Option<i32> {
        match &self.ctl {
            Ctl::Header => matches!(self.act, Act::GoTo(_)).then_some(0),
            Ctl::Edit => None,
            Ctl::Note => self.fold.map(|_| FOLD),
            Ctl::Choice(_, cur) | Ctl::Cards(_, cur) => {
                let at = self.options().iter().position(|o| o == cur);
                Some(at.unwrap_or(0) as i32)
            }
            Ctl::Number { .. } => Some(TYPE),
            _ => Some(0),
        }
    }

    /// How many buttons the left and right arrows go through.
    pub(super) fn buttons(&self) -> i32 {
        match &self.ctl {
            Ctl::Buttons(b) => b.len() as i32,
            Ctl::Hotkey(_) => 2,
            Ctl::Zones(_) => ZONE_BUTTONS.len() as i32,
            _ => 1,
        }
    }

    /// The values of a choice, in order.
    pub(super) fn options(&self) -> Vec<String> {
        match &self.ctl {
            Ctl::Choice(o, _) => o.iter().map(|o| o.0.clone()).collect(),
            Ctl::Cards(o, _) => o.iter().map(|o| o.0.clone()).collect(),
            _ => Vec::new(),
        }
    }
}

pub(super) fn header(title: &str) -> Row {
    row(title, "", Ctl::Header, Act::None)
}

/// A row that only says something.
pub(super) fn note(title: &str, desc: &str) -> Row {
    row(title, desc, Ctl::Note, Act::None)
}

pub(super) fn buttons(labels: &[&str]) -> Ctl {
    Ctl::Buttons(path(labels))
}

pub(super) fn opts(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(v, l)| (v.to_string(), l.to_string()))
        .collect()
}

pub(super) fn toggle(title: &str, desc: &str, on: bool, p: &[&str]) -> Row {
    row(title, desc, Ctl::Toggle(on), Act::Set(path(p)))
}

pub(super) fn choice(title: &str, desc: &str, o: &[(&str, &str)], cur: &str, p: &[&str]) -> Row {
    row(
        title,
        desc,
        Ctl::Choice(opts(o), cur.to_string()),
        Act::Set(path(p)),
    )
}

/// serde's lowercase name of an enum value ("centered", "bottom", ...).
pub(super) fn name_of<T: serde::Serialize>(v: &T) -> String {
    toml::Value::try_from(v)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// One row per known entry of an ordered list setting: shown entries first,
/// in order, with Up/Down/Hide, then the hidden ones with Show.
pub(super) fn list_rows(r: &mut Vec<Row>, p: &[&str], known: &[(&str, &str)], cur: &[String]) {
    let label = |v: &str| {
        known
            .iter()
            .find(|(k, _)| *k == v)
            .map(|(_, l)| l.to_string())
    };
    for v in cur {
        if let Some(l) = label(v) {
            r.push(row(
                &l,
                "",
                buttons(&["Up", "Down", "Hide"]),
                Act::ListItem(path(p), v.clone(), true),
            ));
        }
    }
    for (k, l) in known {
        if !cur.iter().any(|c| c == k) {
            r.push(row(
                l,
                "Hidden",
                buttons(&["Show"]),
                Act::ListItem(path(p), k.to_string(), false),
            ));
        }
    }
}

/// The bottom row and the ☰ pop-up: every item can go in either, both or neither.
pub(super) fn footer_rows(r: &mut Vec<Row>, footer: &crate::config::Footer) {
    let (row_items, popup) = crate::footer::lists(footer);
    let (row_items, popup) = (&row_items, &popup);
    let label = |v: &str| crate::footer::Item::from_name(v).map(|it| it.label());
    let both = |v: &str| row_items.iter().any(|x| x == v) && popup.iter().any(|x| x == v);
    // Beckon settings can't be hidden from both: it is the way back here.
    let keep = |v: &str| v == crate::footer::KEEP && !both(v);
    let moves = |v: &str, to: &str| {
        let mut b = vec!["Up".to_string(), "Down".to_string(), to.to_string()];
        if !keep(v) {
            b.push("Hide".into());
        }
        Ctl::Buttons(b)
    };
    let desc = |v: &str, also: &'static str| {
        if both(v) {
            also
        } else if keep(v) {
            "Always shown somewhere, so Settings stays reachable"
        } else {
            ""
        }
    };
    r.push(header("Bottom row of the menus"));
    for v in row_items {
        if let Some(l) = label(v) {
            r.push(row(
                l,
                desc(v, "Also in the ☰ menu"),
                moves(v, "To menu"),
                Act::Footer(v.clone(), FooterPlace::Row),
            ));
        }
    }
    r.push(header("☰ menu beside the bottom row"));
    for v in popup {
        if let Some(l) = label(v) {
            r.push(row(
                l,
                desc(v, "Also on the bottom row"),
                moves(v, "To row"),
                Act::Footer(v.clone(), FooterPlace::Popup),
            ));
        }
    }
    let hidden: Vec<_> = crate::footer::ALL
        .iter()
        .filter(|(_, n)| !row_items.iter().any(|x| x == n) && !popup.iter().any(|x| x == n))
        .collect();
    if !hidden.is_empty() {
        r.push(header("Not shown"));
        for (it, n) in hidden {
            r.push(row(
                it.label(),
                "",
                buttons(&["Add to row", "Add to menu"]),
                Act::Footer(n.to_string(), FooterPlace::Hidden),
            ));
        }
    }
}
