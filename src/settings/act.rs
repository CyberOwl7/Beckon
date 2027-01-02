//! What a click on a row does.

use super::*;

/// Saves what was typed into the text field of a row.
pub(super) fn commit_edit() {
    let Some((target, text)) = with_settings(|s| s.editing.take()).flatten() else {
        return;
    };
    let name = text.trim();
    match target {
        EditTarget::WeatherCity => {
            write_value(&path(&["clock", "weather_city"]), Some(name.into()));
        }
        EditTarget::CustomColor => {
            if crate::theme::parse_color(name).is_some() {
                let v = format!("#{}", name.strip_prefix('#').unwrap_or(name));
                write_value(&path(&["theme", "custom_color"]), Some(v.into()));
            } else if !name.is_empty() {
                let text = format!("\u{201C}{name}\u{201D} isn't a colour. Type one like #4CC2FF");
                say(text, None);
            }
        }
        EditTarget::Number(path, lo, hi) => match typed_number(name) {
            Some(n) => {
                let fits = n.clamp(lo, hi);
                write_value(&path, Some(fits.into()));
                if fits != n {
                    say(format!("It can be from {lo} to {hi}"), None);
                }
            }
            None if name.is_empty() => {}
            None => say(format!("Type a number from {lo} to {hi}"), None),
        },
        _ if name.is_empty() => {}
        EditTarget::Profile(old) => crate::profiles::rename(&old, name),
        EditTarget::Pin { bar, at, was } => rename_pin(bar, at, &was, name),
    }
    with_settings(|s| s.reload());
}

/// The number at the start of what was typed: "44 px" is 44.
fn typed_number(text: &str) -> Option<i64> {
    let digits = |c: char| c.is_ascii_digit() || c == '-';
    let end = text.find(|c| !digits(c)).unwrap_or(text.len());
    text[..end].parse().ok()
}

/// Where the pin that `was` at `at` is now: the pins may have been moved or
/// removed since.
pub(super) fn find_pin(
    pins: &[crate::pins::Pin],
    at: usize,
    was: &crate::pins::Pin,
) -> Option<usize> {
    // What is in a group may change meanwhile.
    let same =
        |p: &crate::pins::Pin| p.name == was.name && p.target == was.target && p.group == was.group;
    if pins.get(at).is_some_and(same) {
        return Some(at);
    }
    pins.iter().position(same)
}

pub(super) fn rename_pin(bar: bool, at: usize, was: &crate::pins::Pin, name: &str) {
    let mut pins = crate::pins::Pins::load();
    let list = if bar { &mut pins.bar } else { &mut pins.start };
    if let Some(i) = find_pin(list, at, was) {
        list[i].name = name.to_string();
        save_pins(&pins);
    }
}

pub(super) fn save_pins(pins: &crate::pins::Pins) {
    pins.save();
    crate::bar::reload_pins();
}

/// Turns the row of `target` into a text field with `text` in it.
pub(super) fn start_edit(hwnd: HWND, target: EditTarget, text: &str) {
    with_settings(|s| s.editing = Some((target, crate::textbox::TextField::new(text))));
    unsafe {
        let _ = SetFocus(Some(hwnd));
    }
}

pub(super) fn start_pin_edit(hwnd: HWND, bar: bool, at: usize, pin: &crate::pins::Pin) {
    let was = pin.clone();
    start_edit(hwnd, EditTarget::Pin { bar, at, was }, &pin.name);
}

pub(super) fn click(mut hit: Hit) {
    // Clicking anywhere but the rename field saves the new name.
    let in_field = match hit {
        Hit::Ctl(i, _) => {
            with_settings(|s| matches!(s.rows.get(i).map(|r| &r.ctl), Some(Ctl::Edit)))
                == Some(true)
        }
        _ => false,
    };
    if !in_field && holds(|s| s.editing.is_some()) {
        let row = |s: &Settings, i: usize| s.rows.get(i).map(|r| r.act.clone());
        let was = match hit {
            Hit::Ctl(i, _) => with_settings(|s| row(s, i)).flatten(),
            _ => None,
        };
        commit_edit();
        with_settings(|s| s.rebuild());
        // The new name can move rows (profiles are sorted by name): press
        // what was clicked, wherever it is now.
        if let Hit::Ctl(i, part) = hit {
            let now = with_settings(|s| {
                if row(s, i) == was {
                    return Some(i);
                }
                s.rows.iter().position(|r| Some(&r.act) == was.as_ref())
            })
            .flatten();
            match now {
                Some(i) => hit = Hit::Ctl(i, part),
                None => {
                    paint();
                    return;
                }
            }
        }
    }
    if hit != Hit::Search {
        with_settings(|s| s.search_focus = false);
    }
    // A search result heading: open its page with the matches highlighted.
    if let Hit::Ctl(i, _) = hit {
        let jumped = holds(|s| {
            let Some(Act::GoTo(pi)) = s.rows.get(i).map(|r| r.act.clone()) else {
                return false;
            };
            let titles: Vec<String> = s.rows[i + 1..]
                .iter()
                .take_while(|r| !matches!(r.ctl, Ctl::Header))
                .map(|r| r.title.clone())
                .collect();
            s.set_page(PAGES[pi].0);
            s.flash = titles;
            // What matches may be folded away.
            for r in s.page_rows(s.page) {
                if let Some(f) = r.inside.filter(|_| s.flash.contains(&r.title)) {
                    s.open_folds.insert(f);
                }
            }
            s.rebuild();
            let first = s
                .rows
                .iter()
                .position(|r| s.flash.contains(&r.title) && !matches!(r.ctl, Ctl::Header));
            if let Some(i) = first {
                s.show_row(i);
            }
            true
        });
        if jumped {
            paint();
            return;
        }
    }
    match hit {
        Hit::Search => {
            with_settings(|s| {
                s.search_focus = true;
                s.editing = None;
                s.recording = None;
            });
        }
        Hit::Nav(i) => {
            with_settings(|s| s.set_page(PAGES[i].0));
        }
        Hit::ShowBar => {
            let on = !SHOW_BAR.with(|c| c.get());
            SHOW_BAR.with(|c| c.set(on));
            if on {
                crate::bar::reveal_all();
            }
        }
        Hit::Said => {}
        Hit::Undo => {
            if let Some(undo) = with_settings(|s| s.said.take())
                .flatten()
                .and_then(|s| s.undo)
            {
                undo();
                with_settings(|s| s.reload());
            }
        }
        Hit::Ctl(i, FOLD) => {
            with_settings(|s| {
                let Some(fold) = s.rows.get(i).and_then(|r| r.fold) else {
                    return;
                };
                if !s.open_folds.remove(fold) {
                    s.open_folds.insert(fold);
                }
                s.rebuild();
                s.clamp_scroll();
            });
        }
        Hit::Ctl(i, part) => {
            let Some((row, cfg, hwnd, main)) = with_settings(|s| {
                s.rows
                    .get(i)
                    .cloned()
                    .map(|r| (r, s.cfg.clone(), s.hwnd, s.main))
            })
            .flatten() else {
                return;
            };
            let part = match &row.ctl {
                Ctl::Choice(options, cur) if part == PICK => {
                    let theme = Theme::current(cfg.bar.theme, false);
                    match pick_option(options, cur, theme) {
                        Some(p) => p,
                        None => return,
                    }
                }
                _ => part,
            };
            run(&row, part, &cfg, hwnd, main);
            with_settings(|s| {
                s.reload();
                s.clamp_scroll();
            });
        }
    }
    paint();
}

pub(super) fn run(row: &Row, part: i32, cfg: &Config, hwnd: HWND, main: HWND) {
    match (&row.act, &row.ctl) {
        (Act::Set(p), Ctl::Toggle(on)) => write_value(p, Some((!on).into())),
        (Act::Set(p), Ctl::Choice(..) | Ctl::Cards(..)) => {
            if let Some(v) = row.options().get(part as usize) {
                write_value(p, Some(v.as_str().into()));
            }
        }
        (Act::Number(p, range, _), Ctl::Number { value, unit }) => {
            save_slide();
            let target = EditTarget::Number(p.clone(), *range.start(), *range.end());
            start_edit(hwnd, target, format!("{value} {unit}").trim_end());
        }
        (Act::Hotkey(key), _) => {
            if part == 1 {
                set_hotkey(key, "");
                with_settings(|s| s.recording = None);
            } else {
                with_settings(|s| {
                    s.hotkey_warn = None;
                    s.recording = Some(key.clone());
                });
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
        (_, Ctl::Edit) => {}
        (Act::StartPin(i), _) | (Act::BarPin(i), _) => {
            let bar = matches!(row.act, Act::BarPin(_));
            let mut pins = crate::pins::Pins::load();
            let list = if bar { &mut pins.bar } else { &mut pins.start };
            if !list.get(*i).is_some_and(|p| p.name == row.title) {
                // The pins changed since this row was drawn: acting on its
                // position would hit another pin. Show the current list.
                on_pins_changed();
                return;
            }
            let n = list.len();
            match part {
                0 if *i > 0 => list.swap(*i, i - 1),
                1 if *i + 1 < n => list.swap(*i, i + 1),
                2 => {
                    start_pin_edit(hwnd, bar, *i, &list[*i]);
                    return;
                }
                3 => {
                    let (at, gone) = (*i, list.remove(*i));
                    save_pins(&pins);
                    let text = format!("Removed {}", gone.name);
                    say(
                        text,
                        Some(Box::new(move || {
                            let mut pins = crate::pins::Pins::load();
                            let list = if bar { &mut pins.bar } else { &mut pins.start };
                            list.insert(at.min(list.len()), gone);
                            save_pins(&pins);
                        })),
                    );
                    return;
                }
                _ => return,
            }
            save_pins(&pins);
        }
        (Act::BarAdd, _) => {
            let mut pins = crate::pins::Pins::load();
            let changed = match part {
                0 | 1 => {
                    pick(hwnd, part == 0).is_some_and(|p| pins.add_bar(crate::pins::for_path(&p)))
                }
                _ => {
                    let g = pins.new_group();
                    start_pin_edit(hwnd, true, g, &pins.bar[g]);
                    true
                }
            };
            if changed {
                save_pins(&pins);
            }
        }
        (Act::GroupItem(g, k), _) => {
            let mut pins = crate::pins::Pins::load();
            if let Some(grp) = pins.bar.get_mut(*g) {
                // Only the item this row was drawn for (see above).
                let same = grp.items.get(*k).is_some_and(|it| it.name == row.title);
                if !same {
                    on_pins_changed();
                } else {
                    let (g, at, gone) = (*g, *k, grp.items.remove(*k));
                    let was = grp.clone();
                    save_pins(&pins);
                    let text = format!("Removed {} from {}", gone.name, was.name);
                    say(
                        text,
                        Some(Box::new(move || {
                            let mut pins = crate::pins::Pins::load();
                            if let Some(g) = find_pin(&pins.bar, g, &was) {
                                let items = &mut pins.bar[g].items;
                                items.insert(at.min(items.len()), gone);
                                save_pins(&pins);
                            }
                        })),
                    );
                }
            }
        }
        (Act::GroupAdd(g), _) => {
            if let Some(path) = pick(hwnd, part == 1) {
                let mut pins = crate::pins::Pins::load();
                if let Some(grp) = pins.bar.get_mut(*g) {
                    grp.items.push(crate::pins::for_path(&path));
                    save_pins(&pins);
                }
            }
        }
        (Act::StartPinAdd, _) => {
            if let Some(p) = pick(hwnd, part == 1) {
                crate::pins::pin_paths_to_start(&[p]);
            }
        }
        (Act::ListItem(p, v, shown), _) => {
            let mut list = list_value(cfg, p);
            let i = list.iter().position(|x| x == v);
            match (shown, part, i) {
                (false, _, None) => list.push(v.clone()),
                (true, 0, Some(i)) if i > 0 => list.swap(i, i - 1),
                (true, 1, Some(i)) if i + 1 < list.len() => list.swap(i, i + 1),
                (true, 2, Some(i)) => {
                    list.remove(i);
                }
                _ => return,
            }
            write_value(p, Some(str_array(&list)));
        }
        (Act::Footer(v, place), _) => footer_move(cfg, v, *place, part),
        (Act::TrayPin(exe), Ctl::Toggle(on)) => {
            let mut list = cfg.tray.pinned.clone();
            let mut hidden = cfg.tray.hidden.clone();
            let lower = exe.to_lowercase();
            list.retain(|p| p.to_lowercase() != lower);
            hidden.retain(|p| p.to_lowercase() != lower);
            // Off also hides icons Windows Settings promoted.
            if *on {
                hidden.push(lower);
            } else {
                list.push(exe.clone());
            }
            save_tray_lists(&list, &hidden);
        }
        (Act::ZoneMonitor(n), _) => {
            let Some(m) = monitors::all().into_iter().find(|m| m.number == *n) else {
                return;
            };
            if part == 2 {
                let at = POINT {
                    x: (m.rect.left + m.rect.right) / 2,
                    y: (m.rect.top + m.rect.bottom) / 2,
                };
                crate::app::post_action(main, crate::app::Action::ZoneEditor, at);
                return;
            }
            let cur = zones::layout_name(&m);
            let choices = zones::choices(&m);
            let idx = choices.iter().position(|(n, _)| *n == cur);
            let len = choices.len();
            let next = match (idx, part) {
                (Some(k), 0) => (k + len - 1) % len,
                (Some(k), _) => (k + 1) % len,
                (None, _) => 0,
            };
            zones::assign(&m, &choices[next].0);
        }
        (Act::WeatherCity, _) => {
            if part == 1 {
                write_value(&path(&["clock", "weather_city"]), Some("".into()));
            } else {
                let city = cfg.clock.weather_city.clone();
                start_edit(hwnd, EditTarget::WeatherCity, &city);
            }
        }
        (Act::PickMonitor, Ctl::Choice(o, _)) => {
            if let Some(n) = o.get(part as usize).and_then(|(v, _)| v.parse().ok()) {
                with_settings(|s| s.bar_monitor = n);
            }
        }
        (Act::MonitorMode(n), _) => {
            if let Some(v) = row.options().get(part as usize) {
                let key = n.to_string();
                write_values(vec![
                    // The old `monitors` table says it too.
                    (path(&["bar", "monitors", &key]), None),
                    (
                        path(&["bar", "layouts", &key, "mode"]),
                        Some(v.as_str().into()),
                    ),
                ]);
            }
        }
        (Act::MonitorReset(n), _) => {
            let key = n.to_string();
            write_values(vec![
                (path(&["bar", "monitors", &key]), None),
                (path(&["bar", "layouts", &key]), None),
            ]);
        }
        (Act::CustomColor, _) => {
            if part == 1 {
                write_value(&path(&["theme", "custom_color"]), Some("#4CC2FF".into()));
            } else {
                let color = cfg.theme.custom_color.clone();
                start_edit(hwnd, EditTarget::CustomColor, &color);
            }
        }
        (Act::ProfileSave, _) => {
            let text = match crate::profiles::save_current(None) {
                Some(name) => format!("Saved as {name}"),
                None => "The profile could not be saved".into(),
            };
            say(text, None);
        }
        (Act::Profile(name), _) => match part {
            0 => crate::profiles::apply(name),
            1 => {
                if crate::profiles::save_current(Some(name)).is_some() {
                    say(format!("{name} is now the current setup"), None);
                }
            }
            2 => {
                start_edit(hwnd, EditTarget::Profile(name.clone()), name);
            }
            3 => {
                let undo = crate::profiles::delete(name);
                say(format!("Deleted {name}"), Some(Box::new(undo)));
            }
            _ => {}
        },
        (Act::RuleRemove(usize::MAX), _) => {
            let p = crate::paths::config_dir().join("app_rules.toml");
            if !p.exists() {
                crate::apprules::save(Vec::new());
            }
            crate::apps::open(&p.display().to_string());
        }
        (Act::RuleRemove(i), _) => {
            let mut rules = crate::apprules::rules();
            if *i < rules.len() {
                let (at, gone) = (*i, rules.remove(*i));
                crate::apprules::save(rules);
                say(
                    format!("Removed the rule for {}", row.title),
                    Some(Box::new(move || {
                        let mut rules = crate::apprules::rules();
                        rules.insert(at.min(rules.len()), gone);
                        crate::apprules::save(rules);
                    })),
                );
            }
        }
        (Act::Picture(monitor), _) => {
            let at = path(&["desktop", "pictures", monitor]);
            if part == 1 {
                write_value(&at, None);
            } else if let Some(p) = pick_picture(hwnd) {
                write_value(&at, Some(p.into()));
            }
        }
        (Act::QuietRemove(exe), _) => {
            set_quiet_app(exe, false);
            let app = exe.clone();
            say(
                format!("Removed {exe}"),
                Some(Box::new(move || set_quiet_app(&app, true))),
            );
        }
        (Act::QuietAdd, _) => {
            let listed = || cfg.general.quiet_apps.clone();
            if let Some(k) = pick_program(part, cfg, hwnd, listed, "it can't be quieted") {
                set_quiet_app(&k, true);
            }
        }
        (Act::StartupApp(app), Ctl::Toggle(on)) => {
            let turn_on = !on;
            let mut off = cfg.startup.off.clone();
            off.retain(|o| o.trim().to_lowercase() != *app);
            if !turn_on {
                off.push(app.clone());
            }
            tracing::info!(app = %app, on = turn_on, "startup app switched");
            let left = crate::startup::set_in_windows(app, turn_on);
            if off != cfg.startup.off {
                write_value(&path(&["startup", "off"]), Some(str_array(&off)));
            }
            forget_startup_programs();
            if let Some(text) = left {
                crate::install::show_message(text);
            }
        }
        (Act::StartupAdd, _) => {
            let listed = || {
                let mut listed: Vec<String> =
                    startup_programs().into_iter().map(|p| p.name).collect();
                listed.extend(cfg.startup.apps.keys().cloned());
                listed.extend(crate::startwin::last_sign_in().into_iter().map(|s| s.exe));
                listed
            };
            let picked = pick_program(part, cfg, hwnd, listed, "its window can't be changed");
            if let Some(k) = picked {
                let listed = cfg.startup.apps.keys().any(|a| crate::quiet::key(a) == k);
                if !listed {
                    write_value(&path(&["startup", "apps", &k]), Some("minimized".into()));
                }
            }
        }
        (Act::NotifyAccess, Ctl::Buttons(labels)) => {
            match labels.get(part as usize).map(String::as_str) {
                Some("Allow access") | Some("Ask again") => crate::notify::request_access(main),
                _ if crate::notify::access() == crate::notify::Access::NoIdentity => {
                    crate::install::missing_for_notifications().do_it()
                }
                _ => crate::apps::open("ms-settings:privacy-notifications"),
            }
        }
        (Act::About(AboutAct::Folders), _) => match part {
            0 => crate::apps::open(&crate::paths::config_file().to_string_lossy()),
            1 => crate::apps::open(&crate::paths::config_dir().to_string_lossy()),
            _ => crate::apps::open(&crate::paths::log_dir().to_string_lossy()),
        },
        (Act::About(AboutAct::Install), _) => crate::install::spawn_installer(),
        (Act::About(AboutAct::Welcome), _) => crate::welcome::open(main),
        (Act::About(AboutAct::Problem), _) => crate::report::window::open(),
        (Act::About(AboutAct::Report), _) => {
            crate::stats::log_memory();
            crate::textbox::set_clipboard(&crate::stats::report());
            say("Copied. Paste it where you need it", None);
        }
        (Act::About(AboutAct::Update), Ctl::Buttons(labels)) => {
            match (
                labels.get(part as usize).map(String::as_str),
                crate::update::available(),
            ) {
                (Some("Update"), Some(u)) => crate::update::install(u),
                (Some("Restart Beckon"), _) => crate::update::install_downloaded(),
                (Some("What's new"), Some(u)) => crate::apps::open(&u.url),
                _ => crate::update::check(main, true),
            }
        }
        (Act::ForgetOpened, _) => {
            let undo = crate::learn::forget();
            say("Forgot what you opened", Some(Box::new(undo)));
        }
        (Act::About(AboutAct::Backup), _) => {
            let result = if part == 0 {
                save_zip(hwnd)
                    .map(|p| crate::backup::export(&p).map(|_| format!("Saved {}", p.display())))
            } else {
                open_zip(hwnd).map(|p| {
                    crate::backup::import(&p).map(|names| {
                        crate::util::post(main, crate::app::WM_BECKON_CONFIG_CHANGED, 0, 0);
                        crate::bar::reload_pins();
                        format!("Imported {}.", names.join(", "))
                    })
                })
            };
            match result {
                Some(Ok(text)) => {
                    tracing::info!("{text}");
                    say(text, None);
                }
                Some(Err(e)) => crate::install::show_message(&e),
                None => {}
            }
        }
        (Act::About(AboutAct::Uninstall), _) => crate::install::spawn_uninstaller(),
        (Act::About(AboutAct::ShellAtSignIn), _) => {
            let arg = if crate::install::shell_at_sign_in() {
                "--shell-off"
            } else {
                "--shell-on"
            };
            crate::shell::spawn_self(&[arg]);
        }
        (Act::About(AboutAct::Shell), _) => {
            if crate::shell::active() {
                crate::util::post(main, crate::shell::WM_BECKON_SHELL_EXIT, 1, 0);
            } else {
                crate::shell::spawn_self(&["--shell-now"]);
            }
        }
        (Act::About(AboutAct::Pause), _) => {
            if part == 0 {
                crate::app::post_action(main, crate::app::Action::EscapeHatch, POINT::default());
            } else {
                crate::util::post(main, crate::app::WM_BECKON_QUIT, 0, 0);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod pin_tests {
    use super::find_pin;
    use crate::pins::Pin;

    #[test]
    fn a_renamed_pin_is_found_after_it_moved() {
        let pin = |name: &str, target: &str| Pin {
            name: name.into(),
            target: target.into(),
            ..Default::default()
        };
        let (a, b, twin) = (pin("A", "a"), pin("B", "b"), pin("B", "other"));
        let pins = [twin, a.clone(), b.clone(), b.clone()];
        assert_eq!(find_pin(&pins, 1, &a), Some(1));
        assert_eq!(find_pin(&pins, 0, &a), Some(1));
        // The one at its old place comes first.
        assert_eq!(find_pin(&pins, 3, &b), Some(3));
        assert_eq!(find_pin(&pins, 0, &b), Some(2));
        assert_eq!(find_pin(&pins[..1], 5, &a), None);
    }
}
