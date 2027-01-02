//! Writing the settings: config.toml, and the lists in it.

use super::*;

/// Sets (or with None removes) the value at `path` in config.toml, keeping
/// everything else in the file as it is.
pub(super) fn write_value(path: &[String], value: Option<toml_edit::Value>) {
    write_values(vec![(path.to_vec(), value)]);
}

/// Saves one setting.
pub fn set_value(at: &[&str], value: toml_edit::Value) {
    write_value(&path(at), Some(value));
}

/// The answer to the question about updates ("auto" or "tell").
pub fn set_updates(what: &str) {
    write_value(&path(&["general", "updates"]), Some(what.into()));
}

/// Sets (or, with None, removes) several settings in config.toml in one
/// save: one write, so one reload, and never half of a pair on disk.
pub(super) fn write_values(changes: Vec<(Vec<String>, Option<toml_edit::Value>)>) {
    crate::config::edit_file(|doc| {
        for (path, value) in changes {
            let Some((last, parents)) = path.split_last() else {
                return false;
            };
            let mut item = doc.as_item_mut();
            for seg in parents {
                if item.get(seg).is_none() {
                    if let Some(t) = item.as_table_like_mut() {
                        let mut table = toml_edit::Table::new();
                        table.set_implicit(true);
                        t.insert(seg, toml_edit::Item::Table(table));
                    }
                }
                item = &mut item[seg.as_str()];
            }
            let Some(table) = item.as_table_like_mut() else {
                tracing::error!(?path, "config path is not a table");
                return false;
            };
            match value {
                Some(mut v) => {
                    if let Some(old) = table.get(last).and_then(|i| i.as_value()) {
                        *v.decor_mut() = old.decor().clone();
                    }
                    table.insert(last, toml_edit::Item::Value(v));
                }
                None => {
                    table.remove(last);
                }
            }
        }
        true
    });
}

/// Moves a footer item for a press on button `part` of its row.
pub(super) fn footer_move(cfg: &Config, v: &str, place: FooterPlace, part: i32) {
    let (mut row_items, mut popup) = crate::footer::lists(&cfg.footer);
    let (list, other) = match place {
        FooterPlace::Row => (&mut row_items, &mut popup),
        FooterPlace::Popup => (&mut popup, &mut row_items),
        FooterPlace::Hidden => {
            match part {
                0 => row_items.push(v.to_string()),
                1 => popup.push(v.to_string()),
                _ => return,
            }
            save_footer(&row_items, &popup);
            return;
        }
    };
    let Some(i) = list.iter().position(|x| x == v) else {
        return;
    };
    match part {
        0 if i > 0 => list.swap(i, i - 1),
        1 if i + 1 < list.len() => list.swap(i, i + 1),
        2 => {
            list.remove(i);
            if !other.iter().any(|x| x == v) {
                other.push(v.to_string());
            }
        }
        // Hide, unless that would leave Beckon settings nowhere.
        3 if v != crate::footer::KEEP || other.iter().any(|x| x == v) => {
            list.remove(i);
        }
        _ => return,
    }
    save_footer(&row_items, &popup);
}

pub(super) fn save_footer(row_items: &[String], popup: &[String]) {
    write_values(vec![
        (path(&["footer", "items"]), Some(str_array(row_items))),
        (path(&["footer", "popup"]), Some(str_array(popup))),
    ]);
}

/// The current value of a list setting, read from the config file's model.
pub(super) fn list_value(cfg: &Config, p: &[String]) -> Vec<String> {
    let v = toml::Value::try_from(cfg).ok();
    let mut cur = v.as_ref();
    for seg in p {
        cur = cur.and_then(|c| c.get(seg));
    }
    cur.and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Saves which tray programs stay on the bar and which stay behind ^.
pub fn save_tray_lists(pinned: &[String], hidden: &[String]) {
    write_values(vec![
        (path(&["tray", "pinned"]), Some(str_array(pinned))),
        (path(&["tray", "hidden"]), Some(str_array(hidden))),
    ]);
}

/// Adds `exe` to (or takes it off) the "quiet while gaming" list.
pub fn set_quiet_app(exe: &str, on: bool) {
    let cfg = Config::load().unwrap_or_default();
    let k = crate::quiet::key(exe);
    let mut list = cfg.general.quiet_apps;
    let had = list.iter().any(|a| crate::quiet::key(a) == k);
    if on == had {
        return;
    }
    if on {
        list.push(k);
    } else {
        list.retain(|a| crate::quiet::key(a) != k);
    }
    write_value(&path(&["general", "quiet_apps"]), Some(str_array(&list)));
}

pub(super) fn str_array(list: &[String]) -> toml_edit::Value {
    let mut a = toml_edit::Array::new();
    for s in list {
        a.push(s.as_str());
    }
    toml_edit::Value::Array(a)
}
