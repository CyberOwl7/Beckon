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
        Act::Set(p) | Act::SetOrRemove(p) | Act::BoolOrRemove(p) | Act::Number(p, ..) => {
            p.join(" ").replace('_', " ")
        }
        Act::PickMonitor | Act::MonitorMode(_) => "per monitor display screen layout".into(),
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
        ("accent", "theme color colour wallpaper highlight"),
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
/// Shown on both the Cursor menu and Start menu pages, since both menus use it.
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
