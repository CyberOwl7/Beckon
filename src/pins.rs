//! Pinned shortcuts for the start menu (and, later, the bar), kept in
//! `%APPDATA%\Beckon\pins.toml`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    /// Label shown under the icon.
    pub name: String,
    /// What opens: a file, folder, shortcut, URL, or `shell:AppsFolder\<app id>`.
    /// Empty for a group.
    #[serde(default)]
    pub target: String,
    /// A Beckon group: a list of shortcuts that opens like a folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub group: bool,
    /// The shortcuts in a group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Pin>,
}

impl Pin {
    /// Opens as a list (a folder or a group) rather than launching.
    pub fn is_folder(&self) -> bool {
        self.group || is_dir(&self.target)
    }
}

/// Whether `target` is a folder, without ever waiting long for a drive.
/// A path on a local disk is simply asked. One on a network share or a
/// removable or mapped drive can take the better part of a minute to answer
/// when the share or drive is gone, and this is asked from mouse moves and
/// clicks on the thread that also runs the mouse and keyboard hooks: those
/// are asked on a helper thread, waited for briefly the first time, and
/// remembered (and asked again in the background now and then).
pub fn is_dir(target: &str) -> bool {
    if !slow_dir::may_be_slow(target) {
        return std::path::Path::new(target).is_dir();
    }
    slow_dir::is_dir(target)
}

pub use slow_dir::may_be_slow;

pub mod slow_dir {
    use std::collections::HashMap;
    use std::sync::mpsc;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// How long the first question about a path may hold the caller.
    const WAIT: Duration = Duration::from_millis(120);
    /// A remembered answer older than this is checked again (in the background).
    const FRESH: Duration = Duration::from_secs(15);

    struct Known {
        dir: bool,
        at: Instant,
        /// A helper thread is asking right now.
        asking: bool,
    }

    static KNOWN: Mutex<Option<HashMap<String, Known>>> = Mutex::new(None);

    /// A network path, or a drive that is not a fixed local disk.
    pub fn may_be_slow(target: &str) -> bool {
        use windows::Win32::Storage::FileSystem::GetDriveTypeW;
        const DRIVE_FIXED: u32 = 3;
        let t = target.strip_prefix(r"\\?\").unwrap_or(target);
        if t.starts_with(r"\\") || t.starts_with("UNC\\") {
            return true;
        }
        let b = t.as_bytes();
        if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/')
        {
            let root = windows::core::HSTRING::from(format!("{}:\\", b[0] as char));
            return unsafe { GetDriveTypeW(&root) } != DRIVE_FIXED;
        }
        false
    }

    pub fn is_dir(target: &str) -> bool {
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let map = known.get_or_insert_with(HashMap::new);
        if let Some(k) = map.get_mut(target) {
            let (dir, again) = (k.dir, !k.asking && k.at.elapsed() > FRESH);
            k.asking |= again;
            drop(known);
            if again {
                ask(target.to_string(), None);
            }
            return dir;
        }
        // Pins come and go; this only ever holds a handful of paths.
        if map.len() >= 256 {
            map.clear();
        }
        // Never asked: not a folder until the answer says otherwise.
        map.insert(
            target.to_string(),
            Known {
                dir: false,
                at: Instant::now(),
                asking: true,
            },
        );
        drop(known);
        let (tx, rx) = mpsc::channel();
        ask(target.to_string(), Some(tx));
        rx.recv_timeout(WAIT).unwrap_or(false)
    }

    fn ask(target: String, tell: Option<mpsc::Sender<bool>>) {
        let spawned = std::thread::Builder::new()
            .name("beckon-folder-check".into())
            .spawn({
                let target = target.clone();
                move || {
                    let dir = std::path::Path::new(&target).is_dir();
                    store(&target, dir);
                    if let Some(tx) = tell {
                        let _ = tx.send(dir);
                    }
                }
            });
        if spawned.is_err() {
            // No thread: leave it open to be asked again.
            let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(k) = known.as_mut().and_then(|m| m.get_mut(&target)) {
                k.asking = false;
            }
        }
    }

    fn store(target: &str, dir: bool) {
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = known.as_mut().and_then(|m| m.get_mut(target)) {
            *k = Known {
                dir,
                at: Instant::now(),
                asking: false,
            };
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pins {
    /// Start menu grid, in order.
    pub start: Vec<Pin>,
    /// Shortcuts, folders and groups on the bar, in order.
    pub bar: Vec<Pin>,
}

const HEADER: &str =
    "# Beckon pins. Edit here or in the start menu; changes apply next time it opens.\n\n";

pub fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("pins.toml")
}

impl Pins {
    /// Loads pins, writing a few useful defaults on first run. A file that
    /// exists but can't be read or parsed is left alone (`save` refuses too)
    /// and counts as no pins.
    pub fn load() -> Pins {
        Pins::try_load()
            .or_else(|| crate::good::last(&path()))
            .unwrap_or_default()
    }

    /// `load`, or None (logged) for a file that can't be read or parsed.
    pub fn try_load() -> Option<Pins> {
        match std::fs::read_to_string(path()) {
            Ok(text) => toml::from_str(&text)
                .inspect(|_| crate::good::keep(&path(), &text))
                .inspect_err(|e| tracing::error!("pins.toml not read: {e}"))
                .ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let pins = Pins::defaults();
                pins.save();
                Some(pins)
            }
            Err(e) => {
                tracing::error!("pins.toml can't be read: {e}");
                None
            }
        }
    }

    fn defaults() -> Pins {
        Pins {
            start: vec![
                Pin {
                    name: "File Explorer".into(),
                    target: "shell:AppsFolder\\Microsoft.Windows.Explorer".into(),
                    ..Default::default()
                },
                Pin {
                    name: "Settings".into(),
                    target: "shell:AppsFolder\\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel".into(),
                    ..Default::default()
                },
            ],
            bar: Vec::new(),
        }
    }

    pub fn save(&self) {
        crate::util::save_toml(&path(), HEADER, self);
    }

    /// Saves the start grid only. The start menu holds a copy of all pins
    /// from when it opened; saving that whole copy would undo a change made
    /// to the bar's pins meanwhile. The bar's list is taken from the file.
    pub fn save_start(&mut self) {
        let disk = std::fs::read_to_string(path())
            .ok()
            .and_then(|t| toml::from_str::<Pins>(&t).ok());
        if let Some(disk) = disk {
            self.bar = disk.bar;
        }
        self.save();
    }

    pub fn is_start_pinned(&self, target: &str) -> bool {
        self.start
            .iter()
            .any(|p| p.target.eq_ignore_ascii_case(target))
    }

    /// The start grid's pins for this app: by its target, or by a shortcut of
    /// its name (pinned while Windows' app list didn't have it yet).
    pub fn start_pins_of<'a>(
        &'a self,
        app: &'a crate::apps::App,
    ) -> impl Iterator<Item = &'a Pin> + 'a {
        self.start.iter().filter(|p| {
            p.target.eq_ignore_ascii_case(&app.target)
                || shortcut_name(&p.target).is_some_and(|n| n.eq_ignore_ascii_case(&app.name))
        })
    }

    /// Adds to the start grid unless it is already there. Returns true if added.
    pub fn add_start(&mut self, pin: Pin) -> bool {
        if self.is_start_pinned(&pin.target) {
            return false;
        }
        self.start.push(pin);
        true
    }

    pub fn remove_start(&mut self, target: &str) {
        self.start
            .retain(|p| !p.target.eq_ignore_ascii_case(target));
    }

    pub fn is_bar_pinned(&self, target: &str) -> bool {
        !target.is_empty()
            && self
                .bar
                .iter()
                .any(|p| p.target.eq_ignore_ascii_case(target))
    }

    /// Adds to the bar unless it is already there. Returns true if added.
    pub fn add_bar(&mut self, pin: Pin) -> bool {
        if self.is_bar_pinned(&pin.target) {
            return false;
        }
        self.bar.push(pin);
        true
    }

    pub fn remove_bar(&mut self, target: &str) {
        self.bar
            .retain(|p| p.group || !p.target.eq_ignore_ascii_case(target));
    }

    /// A new, empty group on the bar, named "Group", "Group 2", ...
    pub fn new_group(&mut self) -> usize {
        let mut n = 1;
        let name = loop {
            let name = if n == 1 {
                "Group".to_string()
            } else {
                format!("Group {n}")
            };
            if !self.bar.iter().any(|p| p.name == name) {
                break name;
            }
            n += 1;
        };
        self.bar.push(Pin {
            name,
            group: true,
            ..Default::default()
        });
        self.bar.len() - 1
    }
}

/// Pin for an installed app.
pub fn for_app(app: &crate::apps::App) -> Pin {
    Pin {
        name: app.name.clone(),
        target: app.target.clone(),
        ..Default::default()
    }
}

pub fn app_target(id: &str) -> String {
    format!("shell:AppsFolder\\{id}")
}

/// Pin for a dropped or chosen file, folder or shortcut.
pub fn for_path(path: &str) -> Pin {
    let p = std::path::Path::new(path);
    let ext = p
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name = if matches!(ext.as_str(), "lnk" | "url" | "exe" | "appref-ms") {
        p.file_stem()
    } else {
        p.file_name()
    }
    .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
    Pin {
        name,
        target: path.to_string(),
        ..Default::default()
    }
}

/// A program's display name: its version info's description ("Brave
/// Browser"), else its file name with a capital first letter.
pub fn app_name(exe: &str) -> String {
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let wide = windows::core::HSTRING::from(exe);
    let described = unsafe {
        let size = GetFileVersionInfoSizeW(&wide, None);
        let mut buf = vec![0u8; size as usize];
        let mut out = None;
        if size > 0 && GetFileVersionInfoW(&wide, None, size, buf.as_mut_ptr().cast()).is_ok() {
            let mut p = std::ptr::null_mut();
            let mut n = 0u32;
            // First language/code page pair.
            let lang = if VerQueryValueW(
                buf.as_ptr().cast(),
                windows::core::w!("\\VarFileInfo\\Translation"),
                &mut p,
                &mut n,
            )
            .as_bool()
                && n >= 4
            {
                let t = p as *const u16;
                format!("{:04x}{:04x}", *t, *t.add(1))
            } else {
                "040904b0".to_string()
            };
            let key =
                windows::core::HSTRING::from(format!("\\StringFileInfo\\{lang}\\FileDescription"));
            if VerQueryValueW(buf.as_ptr().cast(), &key, &mut p, &mut n).as_bool() && n > 1 {
                let s = std::slice::from_raw_parts(p as *const u16, n as usize);
                let s = String::from_utf16_lossy(s);
                let s = s.trim_end_matches('\0').trim();
                if !s.is_empty() {
                    out = Some(s.to_string());
                }
            }
        }
        out
    };
    described.unwrap_or_else(|| {
        let stem = for_path(exe).name;
        let mut c = stem.chars();
        c.next()
            .map(|f| f.to_uppercase().chain(c).collect())
            .unwrap_or(stem)
    })
}

/// The name of the shortcut `target`; None if it isn't one.
pub fn shortcut_name(target: &str) -> Option<String> {
    let path = std::path::Path::new(target);
    let lnk = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
    lnk.then(|| Some(path.file_stem()?.to_string_lossy().into_owned()))
        .flatten()
}

/// Opens a pin's target.
pub fn launch(pin: &Pin) {
    if pin.group || pin.target.is_empty() {
        return; // a group opens as a list, not as a program
    }
    crate::learn::opened(&crate::apps::with(|a| {
        crate::rank::habit_of(&pin.target, a)
    }));
    crate::bar::starting(&pin.target);
    crate::apps::open(&pin.target);
}

/// Whether a target is a web address (drawn with a globe, no shell icon).
pub fn is_url(target: &str) -> bool {
    let t = target.to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://")
}

/// Adds `path` to the start menu pins and saves (used by drops on the Beckon button).
pub fn pin_paths_to_start(paths: &[String]) -> usize {
    let mut pins = Pins::load();
    let added = paths.iter().filter(|p| pins.add_start(for_path(p))).count();
    if added > 0 {
        pins.save();
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_paths() {
        assert_eq!(for_path(r"C:\x\Firefox.lnk").name, "Firefox");
        assert_eq!(for_path(r"C:\x\notes.txt").name, "notes.txt");
        assert_eq!(for_path(r"C:\Projects").name, "Projects");
    }

    #[test]
    fn finds_an_apps_pins_under_any_name() {
        let app = crate::apps::App {
            name: "Discord".into(),
            target: "shell:AppsFolder\\com.discord".into(),
            id: Default::default(),
        };
        let mut p = Pins::default();
        assert_eq!(p.start_pins_of(&app).count(), 0);
        p.add_start(for_path(r"C:\x\Discord.lnk"));
        p.start[0].name = "Chat".into();
        p.add_start(for_path(r"C:\x\Steam.lnk"));
        let names: Vec<_> = p.start_pins_of(&app).map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Chat"]);
    }

    #[test]
    fn round_trip_and_dedupe() {
        let mut p = Pins::default();
        assert!(p.add_start(for_path(r"C:\a.txt")));
        assert!(!p.add_start(for_path(r"c:\A.TXT")));
        let back: Pins = toml::from_str(&toml::to_string_pretty(&p).unwrap()).unwrap();
        assert_eq!(back.start, p.start);
    }
}
