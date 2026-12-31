//! The order of apps and windows in search, the same for the start menu and
//! the cursor menu: how well the name fits (`search`), how much something is
//! used (`learn`), and that open windows come before what would open one.

use windows::Win32::Foundation::HWND;

use crate::appgroup::AppId;
use crate::apps::App;
use crate::pins::Pin;
use crate::search::{score, score_app};
use crate::winlist::WindowInfo;

/// Added to what fits equally well, so that the order is: windows, pins, apps
/// and Beckon's own commands, open browser tabs, the rest.
const OPEN_WINDOW: u32 = 80;
const PIN: u32 = 60;
const APP: u32 = 40;
pub const TAB: u32 = 35;
const COMMAND: u32 = APP;
/// The window used last gets this on top, each one before it a step less.
const LAST_USED: u32 = 30;
const LAST_USED_STEP: u32 = 5;

/// A window that fits what is typed.
pub struct Window {
    pub score: u32,
    pub info: WindowInfo,
    /// What its app is called.
    pub app: String,
}

/// The app of `apps` a window with this identity belongs to: the one with its
/// own ID first, then one of its program.
fn app_of<'a>(id: &AppId, apps: &'a [App]) -> Option<&'a App> {
    if id.is_empty() {
        return None;
    }
    let own = |a: &&App| !id.aumid.is_empty() && a.id.aumid == id.aumid;
    apps.iter()
        .find(own)
        .or_else(|| apps.iter().find(|a| a.id.matches(id)))
}

/// The app of `apps` that `target` (a pin's, or a program) opens.
pub fn app_named<'a>(target: &str, apps: &'a [App]) -> Option<&'a App> {
    apps.iter()
        .find(|a| a.target.eq_ignore_ascii_case(target))
        .or_else(|| {
            let name = crate::pins::shortcut_name(target)?;
            apps.iter().find(|a| a.name.eq_ignore_ascii_case(&name))
        })
        .or_else(|| {
            let exe = target.to_lowercase();
            let program = exe.ends_with(".exe") && exe.contains(":\\");
            let id = AppId {
                exe,
                ..Default::default()
            };
            program.then(|| app_of(&id, apps)).flatten()
        })
}

/// What use of `target` is remembered as: an app's own target, whichever way
/// it was opened.
pub fn habit_of(target: &str, apps: &[App]) -> String {
    app_named(target, apps).map_or(target, |a| &a.target).into()
}

/// The same for a window.
pub fn habit_of_window(id: &AppId, apps: &[App]) -> String {
    app_of(id, apps).map_or_else(|| id.target(), |a| a.target.clone())
}

/// The open windows that fit `q`, best first; with nothing typed, all of them
/// as last used. `front` is the window in front before search opened: it comes
/// after the others of its app, as you are there already. `ready` is called
/// when more names of apps are known (see `appgroup::name_of`).
pub fn windows(q: &str, apps: &[App], front: HWND, ready: fn()) -> Vec<Window> {
    let list = crate::winlist::windows_mru();
    let handles: Vec<HWND> = list.iter().map(|w| w.hwnd).collect();
    let front = crate::winlist::listed_for(front, &handles);
    let mut before = 0;
    let mut out = Vec::new();
    for info in list {
        let app = crate::appgroup::name_of(info.hwnd, &info.exe, ready);
        let mut fit = 1;
        if !q.is_empty() {
            let place = (front != Some(info.hwnd)).then_some(before);
            before += u32::from(place.is_some());
            let id = crate::appgroup::of_window(info.hwnd);
            let listed = app_of(&id, apps);
            // What the Start menu calls the app counts too.
            let by_app = score_app(q, &app)
                .max(score_app(q, &info.exe))
                .max(listed.and_then(|a| score_app(q, &a.name)));
            let habit =
                || crate::learn::boost(&listed.map_or_else(|| id.target(), |a| a.target.clone()));
            let by_app = by_app.map(|s| s + habit());
            match window_score(by_app, score(q, &info.title), place) {
                Some(s) => fit = s,
                None => continue,
            }
        }
        out.push(Window {
            score: fit,
            info,
            app,
        });
    }
    out.sort_by_key(|w| std::cmp::Reverse(w.score));
    out
}

/// `by_app`: how well its app fits, with the habit of using it. Its title gets
/// none of that: a word in it says little about the app. `place`: how many
/// other windows were used after it, None for the one in front.
fn window_score(by_app: Option<u32>, by_title: Option<u32>, place: Option<u32>) -> Option<u32> {
    let lately = place.map_or(0, |p| LAST_USED.saturating_sub(p * LAST_USED_STEP));
    Some(by_app.max(by_title)? + OPEN_WINDOW + lately)
}

pub fn app(q: &str, app: &App) -> Option<u32> {
    Some(score_app(q, &app.name)? + APP + crate::learn::boost(&app.target))
}

pub fn pin(q: &str, pin: &Pin, apps: &[App]) -> Option<u32> {
    Some(score_app(q, &pin.name)? + PIN + crate::learn::boost(&habit_of(&pin.target, apps)))
}

pub fn command(q: &str, title: &str) -> Option<u32> {
    Some(score_app(q, title)? + COMMAND + crate::learn::boost(title))
}

/// Where the best `most` of `scores` are, best first (the earlier of equals).
pub fn best(scores: &[u32], most: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(scores[i]));
    order.truncate(most);
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn an_app(name: &str, aumid: &str, exe: &str) -> App {
        let target = match aumid {
            "" => format!("C:\\Start\\{name}.lnk"),
            id => crate::pins::app_target(id),
        };
        let id = AppId {
            aumid: aumid.to_lowercase(),
            exe: exe.into(),
            ..Default::default()
        };
        App {
            name: name.into(),
            target,
            id,
        }
    }

    #[test]
    fn an_apps_window_comes_before_what_starts_it() {
        let fit = score("fire", "Firefox").unwrap();
        for habit in [0, 150, 300] {
            let window = |p| window_score(Some(fit + habit), None, p).unwrap();
            // Even the one in front, which comes after the app's others.
            assert!(window(None) > fit + PIN + habit);
            assert!(window(Some(9)) >= window(None));
            assert!(window(Some(0)) > window(Some(1)) && window(Some(1)) > window(None));
        }
    }

    #[test]
    fn a_word_in_a_title_does_not_beat_the_app_of_that_name() {
        let title = score("code", "Merge the code review - Browser");
        let app = score("code", "Code Writer").unwrap() + APP;
        assert!(window_score(None, title, Some(0)).unwrap() < app);
        assert!(window_score(None, None, Some(0)).is_none());
    }

    #[test]
    fn an_app_comes_before_files_that_start_with_what_is_typed() {
        // Equally much used, with or without its maker in front.
        for name in ["Elgato Wave Link", "Wave Link"] {
            let app = score_app("wave link", name).unwrap() + APP;
            assert!(app > score("wave link", "Wave Link Icons").unwrap());
        }
        // But a Settings page of that name before an app with it further on.
        let app = score_app("sound", "Realtek Sound Console").unwrap() + APP;
        for page in ["Sound", "Sound output and input devices"] {
            assert!(crate::find::setting_score("sound", page, "").unwrap() > app);
        }
    }

    #[test]
    fn a_command_is_found_like_an_app() {
        let app = |name| score_app("notes", name).unwrap() + APP;
        let notes = command("notes", "Quick notes").unwrap();
        assert!(notes > app("Git Release Notes"));
        assert!(notes < app("Notes") && notes < app("Notes for Work"));
    }

    #[test]
    fn a_settings_page_of_just_that_name_comes_before_longer_names() {
        let page = crate::find::setting_score("Sound ", "Sound", "").unwrap();
        let longer = score_app("sound", "SoundCraft").unwrap();
        assert!(page > longer + PIN && page > longer + APP);
        // Not before an open window, nor an app that is used a lot.
        assert!(page < window_score(Some(longer), None, None).unwrap());
        assert!(page < longer + APP + 100);
        // With only part of it typed, the app is still first.
        let part = crate::find::setting_score("soun", "Sound", "").unwrap();
        assert!(part < score_app("soun", "SoundCraft").unwrap() + APP);
    }

    #[test]
    fn every_way_to_an_app_is_one_habit() {
        let apps = [
            an_app("Web Mail", "Browser.Mail", ""),
            an_app("Browser", "Browser", r"c:\b\browser.exe"),
            an_app("Chat", "", r"c:\chat\chat.exe"),
        ];
        let of = |aumid: &str, exe: &str| {
            let id = AppId {
                aumid: aumid.into(),
                exe: exe.into(),
                ..Default::default()
            };
            habit_of_window(&id, &apps)
        };
        assert_eq!(of("browser", r"c:\b\browser.exe"), apps[1].target);
        assert_eq!(of("browser.mail", r"c:\b\browser.exe"), apps[0].target);
        assert_eq!(of("", r"c:\chat\app-1.2\chat.exe"), apps[2].target);
        assert_eq!(of("other", r"c:\o\o.exe"), r"shell:appsfolder\other");
        assert_eq!(of("", r"c:\o\app-3.1\o.exe"), r"c:\o\o.exe");
        for t in [
            r"c:\START\chat.LNK",
            r"D:\pins\Chat.lnk",
            r"C:\Chat\Chat.exe",
        ] {
            assert_eq!(habit_of(t, &apps), apps[2].target);
        }
        assert_eq!(habit_of(r"D:\notes.txt", &apps), r"D:\notes.txt");
    }

    #[test]
    fn the_best_come_first_and_equals_stay_in_order() {
        assert_eq!(best(&[5, 9, 5, 7], 3), [1, 3, 0]);
        assert_eq!(best(&[], 3), [0usize; 0]);
    }
}
