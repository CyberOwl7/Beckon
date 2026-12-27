//! The batteries shown on the bar (`[bar] batteries`) and in the cursor menu:
//! the PC's own, if it has one, and those of connected devices ([`crate::bt`]).

use std::sync::Mutex;

use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

use crate::render::Rgba;
use crate::theme::Theme;

/// What has the battery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kind {
    ThisPc,
    Headphones,
    Mouse,
    Keyboard,
    Controller,
    #[default]
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Battery {
    pub kind: Kind,
    pub name: String,
    pub percent: u8,
    pub charging: bool,
    /// The PC's own while it runs on it: how long it lasts, if Windows knows.
    pub minutes_left: Option<u32>,
}

/// At this level and below a battery is shown in red.
const LOW: u8 = 20;
/// Devices on the bar at most; the others are in the last one's hover text.
const ON_BAR: usize = 3;

impl Battery {
    pub fn glyph(&self) -> char {
        match self.kind {
            Kind::Headphones => '\u{E7F6}',
            Kind::Mouse => '\u{E962}',
            Kind::Keyboard => '\u{E765}',
            Kind::Controller => '\u{E7FC}',
            Kind::Other => '\u{E702}',
            // One symbol for each tenth; full, and full while charging, are
            // elsewhere in the font.
            Kind::ThisPc => {
                let tenth = u32::from(self.percent.min(100)) / 10;
                let code = match (self.charging, tenth) {
                    (false, 10) => 0xE83F,
                    (false, t) => 0xE850 + t,
                    (true, 10) => 0xEA93,
                    (true, 9) => 0xE83E,
                    (true, t) => 0xE85A + t,
                };
                char::from_u32(code).unwrap_or('\u{E83F}')
            }
        }
    }

    /// Red when low, unless it is being charged.
    pub fn color(&self, theme: &Theme, normal: Rgba) -> Rgba {
        if self.percent > LOW || self.charging {
            normal
        } else if theme.dark {
            Rgba::hex(0xFF6B6B, 1.0)
        } else {
            Rgba::hex(0xC42B1C, 1.0)
        }
    }

    /// "80%", "80%, charging" or "80%, 3 h 20 min left".
    pub fn status(&self) -> String {
        let level = format!("{}%", self.percent);
        match self.minutes_left {
            _ if self.charging => format!("{level}, charging"),
            Some(m) if m >= 60 => format!("{level}, {} h {} min left", m / 60, m % 60),
            Some(m) => format!("{level}, {m} min left"),
            None => level,
        }
    }

    fn line(&self) -> String {
        format!("{}: {}", self.name, self.status())
    }

    /// Opens the Windows settings page this battery is on.
    pub fn open_settings(&self) {
        crate::apps::open(match self.kind {
            Kind::ThisPc => "ms-settings:powersleep",
            _ => "ms-settings:bluetooth",
        });
    }
}

static PC: Mutex<Option<Battery>> = Mutex::new(None);

/// Reads the PC's own battery again; whether anything about it changed.
pub fn refresh_pc() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    let found = match simulated() {
        Some(list) => list.into_iter().find(|b| b.kind == Kind::ThisPc),
        None => unsafe { GetSystemPowerStatus(&mut status) }
            .ok()
            .and_then(|()| from_status(&status)),
    };
    PC.lock()
        .is_ok_and(|mut pc| std::mem::replace(&mut *pc, found.clone()) != found)
}

/// None without a battery. (A desktop PC reports 100%, and a flag that says
/// that there is none.)
fn from_status(s: &SYSTEM_POWER_STATUS) -> Option<Battery> {
    const CHARGING: u8 = 8;
    const NO_BATTERY: u8 = 128;
    const UNKNOWN: u8 = 255;
    if s.BatteryFlag == UNKNOWN || s.BatteryFlag & NO_BATTERY != 0 || s.BatteryLifePercent > 100 {
        return None;
    }
    let plugged_in = s.ACLineStatus == 1;
    Some(Battery {
        kind: Kind::ThisPc,
        name: "This PC".into(),
        percent: s.BatteryLifePercent,
        charging: s.BatteryFlag & CHARGING != 0,
        minutes_left: (!plugged_in && s.BatteryLifeTime != u32::MAX)
            .then_some(s.BatteryLifeTime / 60),
    })
}

/// Every battery: the PC's own first, then the devices by name.
pub fn all() -> Vec<Battery> {
    let pc = PC.lock().ok().and_then(|b| b.clone());
    pc.into_iter().chain(crate::bt::devices()).collect()
}

/// The batteries on the bar, and those there is no room for.
pub fn for_bar(cfg: &crate::config::Bar) -> (Vec<Battery>, Vec<Battery>) {
    if cfg.batteries {
        split(all())
    } else {
        Default::default()
    }
}

/// The PC's own first, then the emptiest devices.
fn split(mut list: Vec<Battery>) -> (Vec<Battery>, Vec<Battery>) {
    list.sort_by_key(|b| (b.kind != Kind::ThisPc, b.percent));
    let own = list.iter().filter(|b| b.kind == Kind::ThisPc).count();
    let rest = list.split_off(list.len().min(own + ON_BAR));
    (list, rest)
}

/// Hover text of the bar's battery number `i`.
pub fn tip(cfg: &crate::config::Bar, i: usize) -> Option<String> {
    let (shown, rest) = for_bar(cfg);
    let mut lines = vec![shown.get(i)?.line()];
    if i + 1 == shown.len() {
        lines.extend(rest.iter().map(Battery::line));
    }
    Some(lines.join("\n"))
}

/// Batteries to show instead of the real ones, for trying them out on a PC
/// that has none: the lines of `test-batteries.txt` next to the settings, such
/// as "pc 15 charging" or "mouse 40 MX Master". None without that file.
pub fn simulated() -> Option<Vec<Battery>> {
    let path = crate::paths::config_dir().join("test-batteries.txt");
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.lines().filter_map(simulated_line).collect())
}

fn simulated_line(line: &str) -> Option<Battery> {
    let mut words = line.trim().splitn(3, ' ');
    let kind = match words.next()? {
        "pc" => Kind::ThisPc,
        "headphones" => Kind::Headphones,
        "mouse" => Kind::Mouse,
        "keyboard" => Kind::Keyboard,
        "controller" => Kind::Controller,
        _ => Kind::Other,
    };
    let percent = words.next()?.parse().ok().filter(|p| *p <= 100)?;
    let rest = words.next().unwrap_or_default();
    let pc = kind == Kind::ThisPc;
    Some(Battery {
        kind,
        name: if pc { "This PC" } else { rest }.into(),
        percent,
        charging: pc && rest == "charging",
        minutes_left: rest.parse().ok().filter(|_| pc),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, percent: u8) -> Battery {
        Battery {
            kind: Kind::Other,
            name: name.into(),
            percent,
            charging: false,
            minutes_left: None,
        }
    }

    fn status(ac: u8, flag: u8, percent: u8, seconds: u32) -> Option<Battery> {
        from_status(&SYSTEM_POWER_STATUS {
            ACLineStatus: ac,
            BatteryFlag: flag,
            BatteryLifePercent: percent,
            BatteryLifeTime: seconds,
            ..Default::default()
        })
    }

    #[test]
    fn the_pcs_own_battery() {
        // A desktop PC, as measured: 100% of a battery that isn't there.
        assert_eq!(status(1, 128, 100, u32::MAX), None);
        assert_eq!(status(255, 255, 255, u32::MAX), None);
        let text = |b: Option<Battery>| b.map(|b| b.status()).unwrap_or_default();
        assert_eq!(text(status(0, 1, 80, 12_000)), "80%, 3 h 20 min left");
        assert_eq!(text(status(0, 2, 15, 1_500)), "15%, 25 min left");
        assert_eq!(text(status(0, 0, 50, u32::MAX)), "50%");
        assert_eq!(text(status(1, 8, 50, u32::MAX)), "50%, charging");
        assert_eq!(text(status(1, 1, 100, u32::MAX)), "100%");
    }

    #[test]
    fn symbols_follow_the_level() {
        let glyph = |percent, charging| {
            Battery {
                kind: Kind::ThisPc,
                charging,
                ..device("", percent)
            }
            .glyph()
        };
        assert_eq!(glyph(0, false), '\u{E850}');
        assert_eq!(glyph(99, false), '\u{E859}');
        assert_eq!(glyph(100, false), '\u{E83F}');
        assert_eq!(glyph(0, true), '\u{E85A}');
        assert_eq!(glyph(89, true), '\u{E862}');
        assert_eq!(glyph(95, true), '\u{E83E}');
        assert_eq!(glyph(100, true), '\u{EA93}');
    }

    #[test]
    fn the_bar_has_the_pc_and_the_three_emptiest_devices() {
        let pc = Battery {
            kind: Kind::ThisPc,
            ..device("This PC", 90)
        };
        let names = |l: &[Battery]| l.iter().map(|b| b.name.clone()).collect::<Vec<_>>();
        let list = vec![
            pc,
            device("a", 80),
            device("b", 10),
            device("c", 60),
            device("d", 30),
        ];
        let (shown, rest) = split(list);
        assert_eq!(names(&shown), ["This PC", "b", "d", "c"]);
        assert_eq!(names(&rest), ["a"]);
        assert_eq!(split(Vec::new()), (Vec::new(), Vec::new()));
    }

    #[test]
    fn lines_of_the_test_file() {
        let pc = simulated_line("pc 15 charging").unwrap();
        assert!(pc.charging && pc.percent == 15 && pc.kind == Kind::ThisPc);
        assert_eq!(simulated_line("pc 60 95").unwrap().minutes_left, Some(95));
        let mouse = simulated_line("mouse 40 MX Master").unwrap();
        assert_eq!(
            (mouse.name.as_str(), mouse.kind),
            ("MX Master", Kind::Mouse)
        );
        assert_eq!(simulated_line("mouse 140 X"), None);
        assert_eq!(simulated_line(""), None);
    }
}
