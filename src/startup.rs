//! Startup apps, for when Beckon is the shell. Explorer normally starts these
//! once per sign-in; without Explorer nobody would.
//!
//! In Explorer's order: the Run keys of the machine (64- and 32-bit) and the
//! account, the account's RunOnce key (each entry removed as it runs), both
//! Startup folders, then Store apps' startup tasks. Entries turned off in Task
//! Manager's Startup apps page or Settings are skipped, and so are startup
//! tasks of Store apps nobody opened yet (see `Start::Held`).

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

/// Task Manager's on/off switch of an entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// Never touched, which counts as on.
    Unset,
    On,
    Off,
}

impl Switch {
    /// For the log.
    fn why(self) -> &'static str {
        match self {
            Switch::Unset => "never turned off in Windows",
            Switch::On => "turned on in Windows",
            Switch::Off => "turned off in Windows",
        }
    }
}

/// StartupApproved\<list> holds a binary value per entry whose first byte is
/// even when on and odd when off.
fn switch(list: &str, name: &str) -> Switch {
    let mut found = Switch::Unset;
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let Some(k) = open(root, &format!(r"{APPROVED}\{list}"), KEY_READ) else {
            continue;
        };
        for (n, _, d) in values(&k) {
            if !n.eq_ignore_ascii_case(name) {
                continue;
            }
            match d.first() {
                Some(b) if b & 1 == 1 => return Switch::Off,
                Some(_) => found = Switch::On,
                None => {}
            }
        }
    }
    found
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

fn run_key(root: HKEY, path: &str, list: &str) {
    let Some(k) = open(root, path, KEY_READ) else {
        return;
    };
    for (name, kind, data) in values(&k) {
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            continue;
        }
        if name.eq_ignore_ascii_case("Beckon") {
            continue; // that is us, already running as the shell
        }
        let line = as_string(&data);
        let switch = switch(list, &name);
        if switch == Switch::Off {
            let app = exe_of_command(&line).unwrap_or_default();
            tracing::info!(%name, %app, why = switch.why(), "startup entry skipped");
            continue;
        }
        run_command(&line, switch.why());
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

fn startup_folders() -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    if let Some(a) = std::env::var_os("APPDATA") {
        out.push((
            PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup"),
            "StartupFolder",
        ));
    }
    if let Some(p) = std::env::var_os("ProgramData") {
        out.push((
            PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs\StartUp"),
            "StartupFolder",
        ));
    }
    out
}

fn run_folders() {
    for (dir, list) in startup_folders() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case("desktop.ini") || e.path().is_dir() {
                continue;
            }
            let switch = switch(list, &name);
            let app = exe_of_item(&e.path(), &name).unwrap_or_default();
            if switch == Switch::Off {
                tracing::info!(%name, %app, why = switch.why(), "startup item skipped");
                continue;
            }
            tracing::info!(%name, %app, why = switch.why(), "startup item opened");
            open_here(&e.path().to_string_lossy());
        }
    }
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

/// What Beckon does with a Store app's startup task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    Yes(&'static str),
    No(&'static str),
    /// Marked as on, but Windows holds it back: apps can come with their
    /// startup task on, and it only counts once the app was opened or the user
    /// turned it on. Opening such an app here would make it count for good.
    Held,
}

impl Start {
    /// For the log.
    fn why(self) -> &'static str {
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

/// Starts Store apps' startup tasks. Each app starts as if it was clicked:
/// only Explorer can tell an app that this is a startup launch, so some open
/// their window (`startwin` puts it away).
fn run_tasks() {
    // Look at all of them before starting any: a started app has run.
    let mut tasks = Vec::new();
    each_task(|t| {
        let exe = exe_for_task(t.manifest, t.id).unwrap_or_default();
        tasks.push((t.family.to_string(), t.app.to_string(), exe, t.start));
    });
    for (family, id, app, start) in tasks {
        let why = start.why();
        if matches!(start, Start::Yes(_)) {
            tracing::info!(%family, %app, why, "startup task started");
            open_here(&format!("shell:AppsFolder\\{family}!{id}"));
        } else {
            tracing::info!(%family, %app, why, "startup task skipped");
        }
    }
}

struct Task<'a> {
    family: &'a str,
    id: &'a str,
    /// The Application Id that holds it.
    app: &'a str,
    manifest: &'a str,
    start: Start,
}

/// Calls `f` with every Store startup task ("Startup" switches for packaged
/// apps), on or off.
fn each_task(mut f: impl FnMut(&Task)) {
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
            // Turned off at some time and on again, or switched on in Settings.
            let chosen = dword(&tk, "UserEnabledStartupOnce").is_some_and(|v| v != 0)
                || dword(&tk, "LastDisabledTime").is_some_and(|v| v != 0);
            let opened = notes.then(|| {
                app_ran(family, &app)
                    || hidden_app(&manifest, &id)
                        && noted_apps(family).iter().any(|a| app_ran(family, a))
            });
            f(&Task {
                family,
                id: &id,
                app: &app,
                manifest: &manifest,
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

/// Programs that never are the app itself: they start it, or belong to Windows.
const NOT_APPS: &[&str] = &[
    "beckon.exe",
    "cmd.exe",
    "powershell.exe",
    "rundll32.exe",
    "securityhealthsystray.exe",
    "wscript.exe",
];

/// A startup app that is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// Its program file name.
    pub exe: String,
    /// Not started, because it was never opened (see `Start::Held`).
    pub held: bool,
}

/// The startup apps that are on, sorted, for the Startup apps page in Settings.
pub fn programs() -> Vec<Program> {
    let mut out: Vec<String> = Vec::new();
    for (root, path, list) in [
        (HKEY_LOCAL_MACHINE, RUN, "Run"),
        (HKEY_LOCAL_MACHINE, RUN_32, "Run32"),
        (HKEY_CURRENT_USER, RUN, "Run"),
    ] {
        let Some(k) = open(root, path, KEY_READ) else {
            continue;
        };
        for (name, kind, data) in values(&k) {
            if (kind == REG_SZ || kind == REG_EXPAND_SZ) && switch(list, &name) != Switch::Off {
                out.extend(exe_of_command(&as_string(&data)));
            }
        }
    }
    for (dir, list) in startup_folders() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if switch(list, &name) != Switch::Off {
                out.extend(exe_of_item(&e.path(), &name));
            }
        }
    }
    let mut held = Vec::new();
    each_task(|t| match t.start {
        Start::Yes(_) => out.extend(exe_for_task(t.manifest, t.id)),
        Start::Held => held.extend(exe_for_task(t.manifest, t.id)),
        Start::No(_) => {}
    });
    list_programs(out, held)
}

/// One entry per program; one that is started some way isn't held back.
fn list_programs(started: Vec<String>, held: Vec<String>) -> Vec<Program> {
    let all = |list: Vec<String>, held| list.into_iter().map(move |exe| Program { exe, held });
    let mut out: Vec<Program> = all(started, false).chain(all(held, true)).collect();
    out.retain(|p| !NOT_APPS.contains(&p.exe.to_lowercase().as_str()));
    out.sort_by_key(|p| (p.exe.to_lowercase(), p.held));
    out.dedup_by(|a, b| a.exe.eq_ignore_ascii_case(&b.exe));
    out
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
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
            }
            // Let the shell settle (tray window, desktop) first, as Explorer does.
            std::thread::sleep(std::time::Duration::from_secs(2));
            tracing::info!("running startup apps");
            run_key(HKEY_LOCAL_MACHINE, RUN, "Run");
            run_key(HKEY_LOCAL_MACHINE, RUN_32, "Run32");
            run_key(HKEY_CURRENT_USER, RUN, "Run");
            run_once();
            run_folders();
            run_tasks();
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
    fn a_program_started_some_way_is_not_held() {
        let own = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = list_programs(
            own(&["b.exe", "cmd.exe", "App.exe"]),
            own(&["app.exe", "c.exe"]),
        );
        let got: Vec<_> = list.iter().map(|p| (p.exe.as_str(), p.held)).collect();
        assert_eq!(got, [("App.exe", false), ("b.exe", false), ("c.exe", true)]);
    }
}
