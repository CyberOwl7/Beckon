//! Startup apps, for when Beckon is the shell. Explorer normally starts these
//! once per sign-in; without Explorer nobody would.
//!
//! In Explorer's order: the Run keys of the machine (64- and 32-bit) and the
//! account, the account's RunOnce key (each entry removed as it runs), both
//! Startup folders, then Store apps' startup tasks. Entries turned off in Task
//! Manager's Startup apps page or Settings are skipped, and so are startup
//! tasks of Store apps nobody opened yet (see `Start::Held`).
//!
//! Beckon has switches of its own on top (Settings > Startup apps, `off` under
//! `[startup]` in config.toml). They go by program, so an app that adds itself
//! again under another name stays off. Beckon also remembers which entries
//! Windows had turned off (`startup_off.toml`): such a switch can disappear.

use std::path::PathBuf;

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_ONCE: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
const RUN_32: &str = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";
const TASKS: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\SystemAppData";
/// A volatile key: it exists from the first run until the account signs out.
const MARKER: &str = r"Software\Beckon\StartupRanThisSignIn";

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> Option<Key> {
    let mut h = HKEY::default();
    let r = unsafe { RegOpenKeyExW(root, &HSTRING::from(path), None, access, &mut h) };
    (r == ERROR_SUCCESS).then_some(Key(h))
}

/// Every value of a key as (name, type, raw bytes).
fn values(k: &Key) -> Vec<(String, REG_VALUE_TYPE, Vec<u8>)> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut name_len = name.len() as u32;
        let mut kind = REG_VALUE_TYPE(0);
        let mut data = vec![0u8; 8192];
        let mut data_len = data.len() as u32;
        let r = unsafe {
            RegEnumValueW(
                k.0,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind.0),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if r != ERROR_SUCCESS {
            if r == WIN32_ERROR(234) {
                continue; // ERROR_MORE_DATA: a value too long for a command line
            }
            break;
        }
        data.truncate(data_len as usize);
        out.push((
            String::from_utf16_lossy(&name[..name_len as usize]),
            kind,
            data,
        ));
    }
    out
}

fn subkeys(k: &Key) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut len = name.len() as u32;
        let r = unsafe {
            RegEnumKeyExW(
                k.0,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if r != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    out
}

fn as_string(data: &[u8]) -> String {
    let wide: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&wide)
}

fn expand(s: &str) -> String {
    let src = HSTRING::from(s);
    let mut buf = vec![0u16; 4096];
    let n = unsafe { ExpandEnvironmentStringsW(&src, Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return s.to_string();
    }
    String::from_utf16_lossy(&buf[..n.saturating_sub(1)])
}

fn dword(k: &Key, name: &str) -> Option<u32> {
    crate::util::reg_dword(k.0, PCWSTR::null(), &HSTRING::from(name))
}

/// Task Manager's on/off switch of an entry: the first byte of its value in
/// StartupApproved\<list>, even when on and odd when off. None: never touched,
/// which counts as on. One for all users that says off wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Switch {
    user: Option<u8>,
    machine: Option<u8>,
}

impl Switch {
    fn read(list: &str, name: &str) -> Switch {
        let byte = |root| {
            let k = open(root, &format!(r"{APPROVED}\{list}"), KEY_READ)?;
            values(&k)
                .into_iter()
                .find(|(n, ..)| n.eq_ignore_ascii_case(name))
                .and_then(|(_, _, d)| d.first().copied())
        };
        Switch {
            user: byte(HKEY_CURRENT_USER),
            machine: byte(HKEY_LOCAL_MACHINE),
        }
    }

    fn unset(self) -> bool {
        self.user.is_none() && self.machine.is_none()
    }

    fn off(self) -> bool {
        [self.user, self.machine]
            .into_iter()
            .flatten()
            .any(|b| b & 1 == 1)
    }

    fn start(self) -> Start {
        if self.off() {
            Start::No("turned off in Windows")
        } else if self.unset() {
            Start::Yes("never turned off in Windows")
        } else {
            Start::Yes("turned on in Windows")
        }
    }

    /// For the problem report.
    fn describe(self) -> String {
        let one = |b: Option<u8>| b.map_or("none".to_string(), |b| format!("{b:02x}"));
        format!(
            "switch {} (this account) {} (all users)",
            one(self.user),
            one(self.machine)
        )
    }
}

/// Now, as Windows counts time.
fn filetime() -> u64 {
    let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

/// The value Task Manager writes: on, or off since `now`.
fn switch_value(on: bool, now: u64) -> [u8; 12] {
    let mut v = [0u8; 12];
    v[0] = if on { 2 } else { 3 };
    if !on {
        v[4..].copy_from_slice(&now.to_le_bytes());
    }
    v
}

fn write(path: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> bool {
    let mut h = HKEY::default();
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        )
    };
    if r != ERROR_SUCCESS {
        tracing::warn!("startup switch not written ({r:?})");
        return false;
    }
    let k = Key(h);
    let r = unsafe { RegSetValueExW(k.0, &HSTRING::from(name), None, kind, Some(data)) };
    if r != ERROR_SUCCESS {
        tracing::warn!("startup switch not written ({r:?})");
    }
    r == ERROR_SUCCESS
}

/// Starts a Run-key command line the way Windows does: CreateProcess, which
/// also copes with unquoted paths that contain spaces.
fn run_command(line: &str, why: &str) {
    let line = expand(line.trim());
    if line.is_empty() {
        return;
    }
    let mut cmd: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    let si = windows::Win32::System::Threading::STARTUPINFOW {
        cb: std::mem::size_of::<windows::Win32::System::Threading::STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = windows::Win32::System::Threading::PROCESS_INFORMATION::default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let dir = HSTRING::from(home.as_str());
    let ok = unsafe {
        windows::Win32::System::Threading::CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(0),
            None,
            if home.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(dir.as_ptr())
            },
            &si,
            &mut pi,
        )
    };
    match ok {
        Ok(()) => unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(pi.hThread);
            let _ = windows::Win32::Foundation::CloseHandle(pi.hProcess);
            tracing::info!(%line, why, "startup app started");
        },
        Err(e) => {
            // Some entries are documents or URLs rather than programs, and
            // some programs need the shell to ask for administrator rights.
            tracing::warn!(%line, "CreateProcess failed ({e}); trying the shell");
            let (file, args) = crate::util::split_command(&line);
            crate::apps::run_now(file, args);
        }
    }
}

/// Opens a startup item on this (background) thread, as it always was: the
/// launcher thread is for what the user starts, which should not wait
/// behind a dozen startup apps.
fn open_here(target: &str) {
    if let Err(e) = crate::apps::open_now(target) {
        tracing::error!(target, "open failed: {e}");
    }
}

/// Where a startup app is listed.
#[derive(Debug, Clone, PartialEq)]
enum Place {
    /// A Run key: its list in StartupApproved, and the command line.
    Run {
        list: &'static str,
        machine: bool,
        line: String,
    },
    /// A Startup folder.
    Folder { machine: bool, path: PathBuf },
    /// A Store app's startup task and the Application Id that holds it.
    Task { family: String, app: String },
}

impl Place {
    /// Its list in StartupApproved. Store apps have their switch elsewhere.
    fn list(&self) -> Option<&'static str> {
        match self {
            Place::Run { list, .. } => Some(list),
            Place::Folder { .. } => Some("StartupFolder"),
            Place::Task { .. } => None,
        }
    }

    /// The account's own entry, whose switch in Windows Beckon can set.
    fn own(&self) -> bool {
        !matches!(
            self,
            Place::Run { machine: true, .. } | Place::Folder { machine: true, .. }
        )
    }
}

/// One entry of what Windows starts at sign-in.
#[derive(Debug, Clone)]
struct Entry {
    place: Place,
    /// Of the value, file or task.
    name: String,
    /// The program it starts, if that can be told.
    exe: Option<String>,
    switch: Switch,
    /// The values behind `start`, for the problem report.
    raw: String,
    start: Start,
}

impl Entry {
    /// What Beckon calls it: the program, or the entry's own name when that
    /// says nothing about the app.
    fn program(&self) -> &str {
        match &self.exe {
            Some(exe) if !HOSTS.contains(&exe.to_lowercase().as_str()) => exe,
            _ => &self.name,
        }
    }

    /// What `startup_off.toml` calls it.
    fn id(&self) -> Option<String> {
        let list = self.place.list()?;
        Some(format!("{list}|{}", self.name).to_lowercase())
    }

    /// The program for the log; the name of an entry may say too much.
    fn app(&self) -> &str {
        self.exe.as_deref().unwrap_or_default()
    }

    fn run(&self) {
        let why = self.start.why();
        let (name, app) = (&self.name, self.app());
        if !matches!(self.start, Start::Yes(_)) {
            tracing::info!(%name, %app, why, "startup app skipped");
            return;
        }
        match &self.place {
            Place::Run { line, .. } => run_command(line, why),
            Place::Folder { path, .. } => {
                tracing::info!(%name, %app, why, "startup item opened");
                open_here(&path.to_string_lossy());
            }
            // The app starts as if it was clicked: only Explorer can tell an
            // app that this is a startup launch, so some open their window
            // (`startwin` puts it away).
            Place::Task { family, app: id } => {
                tracing::info!(%family, %app, why, "startup task started");
                open_here(&format!("shell:AppsFolder\\{family}!{id}"));
            }
        }
    }
}

/// Beckon's own switches and memory on top of what Windows says.
fn settle(windows: Start, unset: bool, was_off: bool, off_here: bool) -> Start {
    if off_here {
        Start::No("turned off in Beckon")
    } else if was_off && unset {
        Start::No("turned off before, but Windows lost the switch")
    } else {
        windows
    }
}

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Every startup app in Explorer's order, on or off. `off` is the user's list
/// of programs turned off in Beckon.
fn entries(off: &[String]) -> Vec<Entry> {
    let mut out = Vec::new();
    for (root, path, list) in [
        (HKEY_LOCAL_MACHINE, RUN, "Run"),
        (HKEY_LOCAL_MACHINE, RUN_32, "Run32"),
        (HKEY_CURRENT_USER, RUN, "Run"),
    ] {
        let Some(k) = open(root, path, KEY_READ) else {
            continue;
        };
        for (name, kind, data) in values(&k) {
            if kind != REG_SZ && kind != REG_EXPAND_SZ {
                continue;
            }
            if name.eq_ignore_ascii_case("Beckon") {
                continue; // that is us, already running as the shell
            }
            let line = as_string(&data);
            let switch = Switch::read(list, &name);
            out.push(Entry {
                exe: exe_of_command(&line),
                place: Place::Run {
                    list,
                    machine: root == HKEY_LOCAL_MACHINE,
                    line,
                },
                name,
                switch,
                raw: switch.describe(),
                start: switch.start(),
            });
        }
    }
    for (dir, machine) in startup_folders() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case("desktop.ini") || e.path().is_dir() {
                continue;
            }
            let switch = Switch::read("StartupFolder", &name);
            out.push(Entry {
                exe: exe_of_item(&e.path(), &name),
                place: Place::Folder {
                    machine,
                    path: e.path(),
                },
                name,
                switch,
                raw: switch.describe(),
                start: switch.start(),
            });
        }
    }
    tasks(&mut out);
    let was_off = Memory::load().off;
    for e in &mut out {
        let known = e.id().is_some_and(|id| was_off.contains(&id));
        let off_here = off.iter().any(|o| same(o, e.program()));
        let unset = e.place.list().is_some() && e.switch.unset();
        e.start = settle(e.start, unset, known, off_here);
    }
    out
}

/// The entries that were off in Windows when Beckon last looked.
#[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Memory {
    off: std::collections::BTreeSet<String>,
}

impl Memory {
    fn file() -> PathBuf {
        crate::paths::data_dir().join("startup_off.toml")
    }

    fn load() -> Memory {
        std::fs::read_to_string(Self::file())
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        crate::util::save_toml(
            &Self::file(),
            "# Startup apps that were turned off in Windows. Written by Beckon.\n\n",
            self,
        );
    }

    /// An entry whose switch is missing keeps what was known about it.
    fn update(&mut self, id: String, switch: Switch) {
        if switch.off() {
            self.off.insert(id);
        } else if !switch.unset() {
            self.off.remove(&id);
        }
    }
}

fn remember(list: &[Entry]) {
    let old = Memory::load();
    let mut new = Memory {
        off: old.off.clone(),
    };
    for e in list {
        if let Some(id) = e.id() {
            new.update(id, e.switch);
        }
    }
    if new != old {
        new.save();
    }
}

/// Notes what is off in Windows, a while after Beckon started. Also with
/// Explorer as the shell, so that it is known when Beckon becomes the shell.
pub fn remember_later() {
    std::thread::Builder::new()
        .name("startup-switches".into())
        .spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(30));
            com();
            remember(&entries(&[]));
        })
        .ok();
}

/// Shortcuts and Store apps need COM on this thread.
fn com() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        );
    }
}

/// Sets Windows' own switches of `program`, and forgets that it was off when
/// it is turned on. Returns what the user has to do themselves, if anything.
/// Beckon's own switch is in the config.
pub fn set_in_windows(program: &str, on: bool) -> Option<&'static str> {
    let mut memory = Memory::load();
    let mut left = None;
    for e in entries(&[]).iter().filter(|e| same(program, e.program())) {
        if on {
            memory.off.retain(|o| Some(o) != e.id().as_ref());
        }
        match &e.place {
            Place::Task { family, .. } => {
                left = left.or(set_task(family, &e.name, on));
            }
            place => {
                let Some(list) = place.list() else { continue };
                // An entry for all users has its switch where only
                // administrators can write; Beckon's own does the job.
                let wrong = e.switch.user.is_some_and(|b| b & 1 == 1);
                if (place.own() && e.switch.off() == on) || (on && wrong) {
                    write(
                        &format!(r"{APPROVED}\{list}"),
                        &e.name,
                        REG_BINARY,
                        &switch_value(on, filetime()),
                    );
                }
                if on && e.switch.machine.is_some_and(|b| b & 1 == 1) {
                    left = Some("This app is turned off for all users of this PC. Turn it on in Task Manager > Startup apps.");
                }
            }
        }
    }
    memory.save();
    left
}

/// The switch of a Store app's startup task, as Windows' Settings sets it.
fn set_task(family: &str, id: &str, on: bool) -> Option<&'static str> {
    let path = format!(r"{TASKS}\{family}\{id}");
    let state = open(HKEY_CURRENT_USER, &path, KEY_READ).and_then(|k| dword(&k, "State"))?;
    let set = |name, v: u32| write(&path, name, REG_DWORD, &v.to_le_bytes());
    match (state, on) {
        (3, true) => Some("Your organization turned this app's startup off."),
        (4, false) => None, // Beckon's own switch does it
        (0..=2, true) => {
            set("State", 2);
            set("UserEnabledStartupOnce", 1);
            None
        }
        (2, false) => {
            set("State", 1);
            // Seconds since 1970.
            let now = (filetime() / 10_000_000).saturating_sub(11_644_473_600);
            set("LastDisabledTime", now as u32);
            None
        }
        _ => None,
    }
}

/// The account's RunOnce: an entry is removed before it runs, or after it for
/// names that start with "!".
fn run_once() {
    let Some(k) = open(HKEY_CURRENT_USER, RUN_ONCE, KEY_READ | KEY_SET_VALUE) else {
        return;
    };
    for (name, kind, data) in values(&k) {
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            continue;
        }
        let after = name.starts_with('!');
        let delete = || unsafe {
            let _ = RegDeleteValueW(k.0, &HSTRING::from(name.as_str()));
        };
        if !after {
            delete();
        }
        run_command(&as_string(&data), "asked to run once");
        if after {
            delete();
        }
    }
}

/// Both Startup folders, and whether it is the one for all users.
fn startup_folders() -> Vec<(PathBuf, bool)> {
    [("APPDATA", false), ("ProgramData", true)]
        .into_iter()
        .filter_map(|(var, machine)| {
            let base = PathBuf::from(std::env::var_os(var)?);
            Some((
                base.join(r"Microsoft\Windows\Start Menu\Programs\Startup"),
                machine,
            ))
        })
        .collect()
}

/// Installed folder of a package family (the first installed version).
fn package_dir(family: &str) -> Option<PathBuf> {
    let fam = HSTRING::from(family);
    let mut count = 0u32;
    let mut buf_len = 0u32;
    unsafe {
        let _ = GetPackagesByPackageFamily(&fam, &mut count, None, &mut buf_len, None);
        if count == 0 {
            return None;
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; buf_len as usize];
        if GetPackagesByPackageFamily(
            &fam,
            &mut count,
            Some(names.as_mut_ptr()),
            &mut buf_len,
            Some(PWSTR(buf.as_mut_ptr())),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let full = names.first()?;
        let mut len = 0u32;
        let _ = GetPackagePathByFullName(PCWSTR(full.0), &mut len, None);
        let mut path = vec![0u16; len as usize];
        if GetPackagePathByFullName(PCWSTR(full.0), &mut len, Some(PWSTR(path.as_mut_ptr())))
            != ERROR_SUCCESS
        {
            return None;
        }
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(PathBuf::from(String::from_utf16_lossy(&path[..end])))
    }
}

/// What Beckon does with a startup app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Yes(&'static str),
    No(&'static str),
    /// Marked as on, but Windows holds it back: apps can come with their
    /// startup task on, and it only counts once the app was opened or the user
    /// turned it on. Opening such an app here would make it count for good.
    Held,
}

impl Start {
    /// For the log.
    pub fn why(self) -> &'static str {
        match self {
            Start::Yes(why) | Start::No(why) => why,
            Start::Held => "on, but the app was never opened",
        }
    }
}

/// `state` is Windows' StartupTaskState. `chosen`: the user worked its switch.
/// `immediate`: the app may start without having been opened. `opened` is None
/// when Windows doesn't tell; then the state alone decides.
fn decide(state: u32, chosen: bool, immediate: bool, opened: Option<bool>) -> Start {
    match state {
        1 => Start::No("turned off by the user"),
        2 if chosen => Start::Yes("turned on by the user"),
        2 if immediate => Start::Yes("on since it was installed"),
        2 => match opened {
            Some(true) => Start::Yes("on, and the app was opened before"),
            Some(false) => Start::Held,
            None => Start::Yes("on, unknown if the app was ever opened"),
        },
        3 => Start::No("turned off by policy"),
        4 => Start::Yes("turned on by policy"),
        _ => Start::No("off"),
    }
}

/// Whether an app of this package ever ran: Windows notes when it last did.
fn app_ran(family: &str, app: &str) -> bool {
    open(
        HKEY_CURRENT_USER,
        &format!(r"{TASKS}\{family}\HAM\AUI\{app}\V1\LU"),
        KEY_READ,
    )
    .is_some()
}

/// The apps of a package Windows keeps such notes on.
fn noted_apps(family: &str) -> Vec<String> {
    open(
        HKEY_CURRENT_USER,
        &format!(r"{TASKS}\{family}\HAM\AUI"),
        KEY_READ,
    )
    .map(|k| subkeys(&k))
    .unwrap_or_default()
}

/// The `<Application>` element in `manifest` that holds the startup task
/// `task_id`, and where the task's id stands in it.
fn application<'a>(manifest: &'a str, task_id: &str) -> Option<(&'a str, usize)> {
    let at = manifest.find(&format!("TaskId=\"{task_id}\""))?;
    let start = manifest[..at].rfind("<Application ")?;
    let end = manifest[at..]
        .find("</Application>")
        .map_or(manifest.len(), |e| at + e);
    Some((&manifest[start..end], at - start))
}

/// The Application Id in `manifest` that holds the startup task `task_id`.
fn app_for_task(manifest: &str, task_id: &str) -> Option<String> {
    let (tag, _) = application(manifest, task_id)?;
    let id_at = tag.find(" Id=\"")? + 5;
    let id_end = tag[id_at..].find('"')? + id_at;
    Some(tag[id_at..id_end].to_string())
}

/// True for a task that counts from the installation on.
fn immediate(manifest: &str, task_id: &str) -> bool {
    let Some((app, at)) = application(manifest, task_id) else {
        return false;
    };
    let from = app[..at].rfind('<').unwrap_or(0);
    let to = app[at..].find('>').map_or(app.len(), |e| at + e);
    let tag = &app[from..to];
    tag.contains(":ImmediateRegistration=\"true\"") && tag.contains(" Enabled=\"true\"")
}

/// True for an app without an entry in Start: nobody can open it, so opening
/// another app of its package is what counts.
fn hidden_app(manifest: &str, task_id: &str) -> bool {
    application(manifest, task_id).is_some_and(|(app, _)| app.contains("AppListEntry=\"none\""))
}

/// Adds every Store startup task ("Startup" switches for packaged apps).
fn tasks(out: &mut Vec<Entry>) {
    let Some(root) = open(HKEY_CURRENT_USER, TASKS, KEY_READ) else {
        return;
    };
    let families = subkeys(&root);
    // Without a note on any app, a missing one says nothing.
    let notes = families
        .iter()
        .any(|f| noted_apps(f).iter().any(|a| app_ran(f, a)));
    for family in &families {
        let Some(fk) = open(HKEY_CURRENT_USER, &format!(r"{TASKS}\{family}"), KEY_READ) else {
            continue;
        };
        for id in subkeys(&fk) {
            let Some(tk) = open(
                HKEY_CURRENT_USER,
                &format!(r"{TASKS}\{family}\{id}"),
                KEY_READ,
            ) else {
                continue;
            };
            let Some(state) = dword(&tk, "State") else {
                continue;
            };
            let Some(dir) = package_dir(family) else {
                continue;
            };
            let Ok(manifest) = std::fs::read_to_string(dir.join("AppxManifest.xml")) else {
                continue;
            };
            let Some(app) = app_for_task(&manifest, &id) else {
                continue;
            };
            let user = dword(&tk, "UserEnabledStartupOnce");
            let disabled = dword(&tk, "LastDisabledTime");
            // Turned off at some time and on again, or switched on in Settings.
            let chosen = [user, disabled].into_iter().flatten().any(|v| v != 0);
            let opened = notes.then(|| {
                app_ran(family, &app)
                    || hidden_app(&manifest, &id)
                        && noted_apps(family).iter().any(|a| app_ran(family, a))
            });
            out.push(Entry {
                exe: exe_for_task(&manifest, &id),
                place: Place::Task {
                    family: family.clone(),
                    app,
                },
                name: id.clone(),
                switch: Switch::default(),
                raw: format!(
                    "state {state}, on by user {user:?}, off at {disabled:?}, opened {opened:?}"
                ),
                start: decide(state, chosen, immediate(&manifest, &id), opened),
            });
        }
    }
}

/// The program file name a Run-key command line starts. Squirrel apps (Discord)
/// go through "Update.exe --processStart App.exe": that is the app.
fn exe_of_command(line: &str) -> Option<String> {
    let line = expand(line.trim());
    let lower = line.to_ascii_lowercase();
    let (text, low) = match lower.find("--processstart ") {
        Some(i) => {
            let at = i + "--processstart ".len();
            (&line[at..], &lower[at..])
        }
        None => (line.as_str(), lower.as_str()),
    };
    let end = low.find(".exe")? + 4;
    let path = text[..end].trim_start().trim_start_matches('"');
    path.rsplit(['\\', '/']).next().map(str::to_string)
}

/// The same for a program and its arguments apart, as in a shortcut.
pub fn exe_of_launch(target: &str, args: &str) -> Option<String> {
    // Only Squirrel's arguments name the app; others may name any program.
    if args.to_ascii_lowercase().contains("--processstart ") {
        exe_of_command(args)
    } else {
        exe_of_command(target)
    }
}

/// The same for an item of a Startup folder.
fn exe_of_item(path: &std::path::Path, name: &str) -> Option<String> {
    if name.to_ascii_lowercase().ends_with(".lnk") {
        crate::jumplist::shortcut(path).and_then(|s| exe_of_launch(&s.target, &s.args))
    } else {
        exe_of_command(name)
    }
}

/// The program of the app that holds the startup task `task_id`.
fn exe_for_task(manifest: &str, task_id: &str) -> Option<String> {
    let (app, at) = application(manifest, task_id)?;
    // The startup extension may name its own program; it is the last one
    // before the task, after the app's.
    let from = app[..at].rfind("Executable=\"")? + "Executable=\"".len();
    let end = app[from..].find('"')? + from;
    app[from..end]
        .rsplit(['\\', '/'])
        .next()
        .map(str::to_string)
}

/// Programs that start any app: the entry's name says more.
const HOSTS: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "rundll32.exe",
    "securityhealthsystray.exe",
    "wscript.exe",
];

/// A startup app for the Startup apps page in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// Its program file name, or the entry's name.
    pub name: String,
    pub start: Start,
}

/// Every startup app, sorted. Beckon's own switches are not in it.
pub fn programs() -> Vec<Program> {
    let list = entries(&[]);
    remember(&list);
    list_programs(list.iter().map(|e| (e.program(), e.start)))
}

/// One line per program; one that is started some way is on.
fn list_programs<'a>(list: impl Iterator<Item = (&'a str, Start)>) -> Vec<Program> {
    let mut out: Vec<Program> = list
        .map(|(name, start)| Program {
            name: name.to_string(),
            start,
        })
        .collect();
    let rank = |s: Start| match s {
        Start::Yes(_) => 0,
        Start::Held => 1,
        Start::No(_) => 2,
    };
    out.sort_by_key(|p| (p.name.to_lowercase(), rank(p.start)));
    out.dedup_by(|a, b| same(&a.name, &b.name));
    out
}

/// The programs Beckon starts at the next sign-in.
pub fn starting(off: &[String]) -> Vec<String> {
    com();
    let list = entries(off);
    remember(&list);
    list_programs(list.iter().map(|e| (e.program(), e.start)))
        .into_iter()
        .filter(|p| matches!(p.start, Start::Yes(_)))
        .map(|p| p.name)
        .collect()
}

/// For the problem report: every entry with the values Beckon read, and
/// what started the ones that run although they are off.
pub fn explain(c: &mut crate::report::clean::Cleaner) -> String {
    use std::fmt::Write;
    let off = crate::config::Config::load().map_or(Vec::new(), |c| c.startup.off);
    com();
    let running = crate::launchedby::running();
    let mut s = String::new();
    for e in entries(&off) {
        let app = match &e.exe {
            Some(exe) => c.program(exe),
            None => "(not a program)".into(),
        };
        let place = match &e.place {
            Place::Run { list, machine, .. } if *machine => format!("{list} key, all users"),
            Place::Run { .. } => "Run key".into(),
            Place::Folder { machine: true, .. } => "Startup folder, all users".into(),
            Place::Folder { .. } => "Startup folder".into(),
            Place::Task { .. } => "Store app".into(),
        };
        let on = matches!(e.start, Start::Yes(_));
        let _ = writeln!(
            s,
            "{app}: {}, {} [{place}; {}]",
            if on { "on" } else { "off" },
            e.start.why(),
            e.raw
        );
        if on {
            continue;
        }
        for by in running.iter().filter(|r| same(&r.exe, e.app())).take(1) {
            let by = match &by.by {
                crate::launchedby::By::Program(exe) => c.program(exe),
                other => other.name().to_string(),
            };
            let _ = writeln!(s, "  runs now, started by {by}");
        }
    }
    s
}

/// Logs startup apps that run although Beckon skipped them, and what the Task
/// Scheduler started: neither is Beckon's doing. Once at a minute after the
/// startup apps and once when most tasks have run.
fn watch_others(skipped: Vec<String>) {
    std::thread::Builder::new()
        .name("startup-check".into())
        .spawn(move || {
            use crate::launchedby::By;
            let mut told: Vec<String> = Vec::new();
            for wait in [60, 240] {
                std::thread::sleep(std::time::Duration::from_secs(wait));
                for r in crate::launchedby::running() {
                    let skipped = skipped.iter().any(|x| same(x, &r.exe));
                    if !(skipped || r.by == By::Scheduler)
                        || told.contains(&r.exe)
                        || told.len() >= 40
                    {
                        continue;
                    }
                    let app = &r.exe;
                    match &r.by {
                        By::Program(launcher) => {
                            tracing::info!(%app, skipped, %launcher, "running, not started by Beckon's startup")
                        }
                        by => {
                            tracing::info!(%app, skipped, status = by.name(), "running, not started by Beckon's startup")
                        }
                    }
                    told.push(r.exe);
                }
            }
        })
        .ok();
}

/// True the first time it is called in this sign-in.
fn first_in_sign_in() -> bool {
    let mut h = HKEY::default();
    let mut disp = REG_CREATE_KEY_DISPOSITION(0);
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(MARKER),
            None,
            None,
            REG_OPTION_VOLATILE,
            KEY_READ,
            None,
            &mut h,
            Some(&mut disp),
        )
    };
    if r != ERROR_SUCCESS {
        return true;
    }
    let _ = Key(h);
    disp == REG_CREATED_NEW_KEY
}

/// Runs the startup apps once per sign-in, on a background thread.
pub fn run_once_per_sign_in() {
    if !first_in_sign_in() {
        tracing::info!("startup apps already ran this sign-in");
        return;
    }
    crate::startwin::start();
    std::thread::Builder::new()
        .name("startup-apps".into())
        .spawn(|| {
            com();
            // Let the shell settle (tray window, desktop) first, as Explorer does.
            std::thread::sleep(std::time::Duration::from_secs(2));
            tracing::info!("running startup apps");
            let off = crate::config::Config::load().map_or(Vec::new(), |c| c.startup.off);
            // Look at all of them before starting any: a started app has run.
            let list = entries(&off);
            remember(&list);
            let run = |e: &&Entry| matches!(e.place, Place::Run { .. });
            list.iter().filter(run).for_each(Entry::run);
            run_once();
            list.iter().filter(|e| !run(e)).for_each(Entry::run);
            watch_others(
                list.iter()
                    .filter(|e| !matches!(e.start, Start::Yes(_)))
                    .filter_map(|e| e.exe.clone())
                    .collect(),
            );
            tracing::info!("startup apps done");
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_of_a_command_line() {
        let e = |s: &str| exe_of_command(s).unwrap_or_default();
        assert_eq!(
            e(r#""C:\Program Files\Steam\steam.exe" -silent"#),
            "steam.exe"
        );
        assert_eq!(e(r"C:\Program Files\App\My App.exe --x"), "My App.exe");
        assert_eq!(
            e(r#""C:\D\Update.exe" --processStart Discord.exe"#),
            "Discord.exe"
        );
        assert_eq!(e("notes.txt"), "");
        // Shortcuts keep the arguments apart.
        let l = |t: &str, a: &str| exe_of_launch(t, a).unwrap_or_default();
        assert_eq!(
            l(r"C:\S\Update.exe", r#"--processStart "Slack.exe""#),
            "Slack.exe"
        );
        assert_eq!(l(r"C:\A\app.exe", "--with other.exe"), "app.exe");
    }

    #[test]
    fn program_of_a_startup_task() {
        let m = r#"<Application Id="App" Executable="WaveLink\Elgato.WaveLink.exe"><Extensions>
            <desktop:Extension Category="windows.startupTask"><desktop:StartupTask TaskId="T1"/>
            </desktop:Extension></Extensions></Application>"#;
        assert_eq!(
            exe_for_task(m, "T1").as_deref(),
            Some("Elgato.WaveLink.exe")
        );
        assert_eq!(app_for_task(m, "T1").as_deref(), Some("App"));
        assert_eq!(exe_for_task(m, "T2"), None);
    }

    #[test]
    fn unopened_store_apps_are_held_back() {
        let yes = |s: Start| matches!(s, Start::Yes(_));
        // On since the installation, but nobody opened the app.
        assert_eq!(decide(2, false, false, Some(false)), Start::Held);
        assert!(yes(decide(2, false, false, Some(true))));
        assert!(yes(decide(2, true, false, Some(false))));
        assert!(yes(decide(2, false, true, Some(false))));
        // Windows doesn't tell: as before.
        assert!(yes(decide(2, false, false, None)));
        assert!(yes(decide(4, false, false, Some(false))));
        for off in [0, 1, 3, 9] {
            assert!(matches!(decide(off, true, true, Some(true)), Start::No(_)));
        }
    }

    #[test]
    fn what_the_manifest_says_about_a_task() {
        let m = r#"<Applications><Application Id="Main" Executable="Main.exe">
            <uap:VisualElements DisplayName="Main"/><Extensions>
            <desktop:StartupTask TaskId="T1" Enabled="true"/></Extensions></Application>
            <Application Id="Helper" Executable="Helper.exe">
            <uap:VisualElements AppListEntry="none"/><Extensions>
            <desktop:StartupTask rescap5:ImmediateRegistration="true" TaskId="T2" Enabled="true"/>
            <desktop:StartupTask TaskId="T3" Enabled="false" x:ImmediateRegistration="true"/>
            </Extensions></Application></Applications>"#;
        assert_eq!(app_for_task(m, "T2").as_deref(), Some("Helper"));
        assert_eq!(exe_for_task(m, "T1").as_deref(), Some("Main.exe"));
        assert!(!hidden_app(m, "T1") && hidden_app(m, "T2") && !hidden_app(m, "T9"));
        assert!(!immediate(m, "T1") && immediate(m, "T2") && !immediate(m, "T3"));
    }

    #[test]
    fn a_program_started_some_way_is_on() {
        let (yes, no) = (Start::Yes("on"), Start::No("off"));
        let list = [
            ("b.exe", no),
            ("App.exe", Start::Held),
            ("app.exe", yes),
            ("c.exe", no),
            ("C.exe", Start::Held),
        ];
        let got: Vec<_> = list_programs(list.into_iter())
            .into_iter()
            .map(|p| (p.name, p.start))
            .collect();
        assert_eq!(
            got,
            [
                ("app.exe".to_string(), yes),
                ("b.exe".to_string(), no),
                ("C.exe".to_string(), Start::Held)
            ]
        );
    }

    #[test]
    fn switches_of_windows() {
        let s = |user, machine| Switch { user, machine };
        let on = |s: Switch| matches!(s.start(), Start::Yes(_));
        assert!(on(s(None, None)) && s(None, None).unset());
        assert!(on(s(Some(2), None)) && on(s(None, Some(6))));
        assert!(!on(s(Some(3), None)) && !on(s(Some(2), Some(7))) && !on(s(Some(1), None)));
        assert_eq!(
            s(Some(3), None).describe(),
            "switch 03 (this account) none (all users)"
        );
        assert_eq!(switch_value(true, 99), [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            switch_value(false, 0x0102),
            [3, 0, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn off_in_beckon_wins_and_a_lost_switch_stays_off() {
        let yes = Start::Yes("on");
        assert_eq!(settle(yes, false, false, false), yes);
        assert!(matches!(settle(yes, false, false, true), Start::No(_)));
        assert!(matches!(settle(yes, true, true, false), Start::No(_)));
        // Turned on in Windows since.
        assert_eq!(settle(yes, false, true, false), yes);
        let mut m = Memory::default();
        let s = |user| Switch {
            user,
            machine: None,
        };
        m.update("run|a".into(), s(Some(3)));
        m.update("run|a".into(), s(None));
        assert!(m.off.contains("run|a"));
        m.update("run|a".into(), s(Some(2)));
        assert!(m.off.is_empty());
    }

    /// Turns an entry of its own off and on in the registry of the test
    /// account (Wine): `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn switching_an_entry_in_the_registry() {
        let name = "BeckonSwitchTest";
        let line: Vec<u8> = "\"C:\\x\\SwitchTest.exe\" /background\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(write(RUN, name, REG_SZ, &line));
        let find = |off: &[String]| {
            entries(off)
                .into_iter()
                .find(|e| e.name == name)
                .expect("the entry")
        };
        let on = |e: Entry| matches!(e.start, Start::Yes(_));
        assert_eq!(find(&[]).program(), "SwitchTest.exe");
        assert!(on(find(&[])));
        assert!(!on(find(&["switchtest.exe".into()])));
        assert_eq!(set_in_windows("switchtest.exe", false), None);
        assert_eq!(find(&[]).switch.user, Some(3));
        assert!(!on(find(&[])));
        // The switch disappears: it stays off until it is turned on.
        remember(&entries(&[]));
        let list = open(
            HKEY_CURRENT_USER,
            &format!(r"{APPROVED}\Run"),
            KEY_SET_VALUE,
        )
        .unwrap();
        unsafe {
            let _ = RegDeleteValueW(list.0, &HSTRING::from(name));
        }
        assert_eq!(find(&[]).switch.user, None);
        assert!(!on(find(&[])));
        assert_eq!(set_in_windows("SwitchTest.exe", true), None);
        assert!(on(find(&[])));
        let run = open(HKEY_CURRENT_USER, RUN, KEY_SET_VALUE).unwrap();
        unsafe {
            let _ = RegDeleteValueW(run.0, &HSTRING::from(name));
            let _ = RegDeleteValueW(list.0, &HSTRING::from(name));
        }
    }
}
