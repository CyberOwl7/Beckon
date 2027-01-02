//! Per-user install: copies beckon.exe to %LOCALAPPDATA%\Programs\Beckon, adds
//! an Apps & features entry and a Start menu shortcut, starts Beckon when you
//! sign in, and gives the installed exe notification access (package identity).
//! No administrator rights are needed. `beckon --uninstall` undoes all of it.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

use crate::ask::Kind;

const CREATE_NO_WINDOW: u32 = windows::Win32::System::Threading::CREATE_NO_WINDOW.0;
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const WINLOGON_KEY: PCWSTR = w!("Software\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon");
const UNINSTALL_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Beckon");

const MANIFEST: &str = include_str!("../packaging/AppxManifest.xml");
const ASSETS: [(&str, &[u8]); 3] = [
    (
        "Square150x150Logo.png",
        include_bytes!("../packaging/Assets/Square150x150Logo.png"),
    ),
    (
        "Square44x44Logo.png",
        include_bytes!("../packaging/Assets/Square44x44Logo.png"),
    ),
    (
        "StoreLogo.png",
        include_bytes!("../packaging/Assets/StoreLogo.png"),
    ),
];

/// `%LOCALAPPDATA%\Programs\Beckon`.
pub fn install_dir() -> PathBuf {
    crate::paths::env_folder("LOCALAPPDATA")
        .join("Programs")
        .join("Beckon")
}

pub fn installed_exe() -> PathBuf {
    install_dir().join("beckon.exe")
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// Is this process the installed copy?
pub fn running_installed() -> bool {
    std::env::current_exe().is_ok_and(|e| same_path(&e, &installed_exe()))
}

pub fn is_installed() -> bool {
    installed_exe().exists()
}

/// A build inside a source checkout (target\release\beckon.exe next to Cargo.toml).
pub fn is_dev_build() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent()?.parent()?.parent().map(Path::to_path_buf))
        .is_some_and(|root| root.join("Cargo.toml").exists())
}

fn message(text: &str, kind: Kind) -> bool {
    crate::ask::show("Beckon", text, kind)
}

// ---------- Registry (the account's own part) ----------

fn set_string(key: PCWSTR, name: &str, value: &str) {
    let bytes: Vec<u8> = value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let _ = crate::util::reg_set(key, name, REG_SZ, &bytes);
}

fn set_dword(key: PCWSTR, name: &str, value: u32) {
    let _ = crate::util::reg_set(key, name, REG_DWORD, &value.to_le_bytes());
}

fn get_string(key: PCWSTR, name: &str) -> Option<String> {
    crate::util::reg_string(HKEY_CURRENT_USER, key, &HSTRING::from(name))
}

fn delete_value(key: PCWSTR, name: &str) {
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, &HSTRING::from(name));
    }
}

/// Developer Mode lets Beckon register its notification package without a certificate.
pub fn developer_mode() -> bool {
    crate::util::reg_dword(
        HKEY_LOCAL_MACHINE,
        w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\AppModelUnlock"),
        w!("AllowDevelopmentWithoutDevLicense"),
    ) == Some(1)
}

// ---------- Autostart ----------

/// Starts the installed Beckon when you sign in (or stops doing so). Only the
/// installed copy manages this, so a test build never takes over autostart.
pub fn apply_autostart(on: bool) {
    if !running_installed() {
        return;
    }
    let cmd = format!("\"{}\"", installed_exe().display());
    let current = get_string(RUN_KEY, "Beckon");
    if on && current.as_deref() != Some(cmd.as_str()) {
        set_string(RUN_KEY, "Beckon", &cmd);
        tracing::info!("autostart on");
    } else if !on && current.is_some() {
        delete_value(RUN_KEY, "Beckon");
        tracing::info!("autostart off");
    }
}

// ---------- Helpers ----------

/// PowerShell running `script`, with no window.
fn powershell_command(script: &str) -> std::process::Command {
    let mut c = std::process::Command::new(crate::util::system_program(
        r"WindowsPowerShell\v1.0\powershell.exe",
    ));
    c.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ])
    .creation_flags(CREATE_NO_WINDOW);
    c
}

/// Runs PowerShell with no window and waits up to `timeout`.
fn powershell(script: &str, timeout: Duration) -> bool {
    let Ok(mut child) = powershell_command(script).spawn() else {
        return false;
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(200)),
            _ => {
                let _ = child.kill();
                return false;
            }
        }
    }
}

fn ps_quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "''"))
}

/// Asks a running Beckon to quit and waits until it has.
fn stop_running() {
    wait_stopped(crate::app::request_quit_quiet());
}

/// Waits (up to 15 s) for a Beckon that was asked to quit to be gone.
fn wait_stopped(was_running: bool) {
    if !was_running {
        return;
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        let open = unsafe {
            OpenMutexW(
                SYNCHRONIZATION_SYNCHRONIZE,
                false,
                w!("Local\\Beckon.Instance"),
            )
        };
        match open {
            Ok(h) => unsafe {
                let _ = CloseHandle(h);
            },
            Err(_) => break,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Let it finish restoring the taskbar and exit.
    std::thread::sleep(Duration::from_millis(500));
}

fn create_shortcut(lnk: &Path, target: &Path) -> windows::core::Result<()> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        link.SetDescription(w!("Beckon taskbar"))?;
        if let Some(dir) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(lnk.as_os_str()), true)
    }
}

fn start_menu_shortcut() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Microsoft\\Windows\\Start Menu\\Programs\\Beckon.lnk")
}

/// True when the notification package is registered for `dir` already.
fn package_current(dir: &Path) -> bool {
    let state = crate::state::State::load();
    state.package_dir.as_deref() == Some(&*dir.display().to_string())
        && state.package_manifest.as_deref() == Some(&*manifest_hash())
        && powershell(
            "if (Get-AppxPackage -Name 'Beckon') { exit 0 } else { exit 1 }",
            Duration::from_secs(30),
        )
}

/// Identifies the manifest built into this exe (FNV-1a), so a newer build with
/// new capabilities registers its manifest again.
fn manifest_hash() -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in MANIFEST.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// What notifications still need before Beckon can show them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Missing {
    /// Only an installed Beckon can be registered with Windows.
    Install,
    DeveloperMode,
    /// Everything is there; Beckon registers itself and starts again.
    Restart,
}

impl Missing {
    pub fn why(self) -> &'static str {
        match self {
            Missing::Install => "Beckon can show your notifications once it is installed for your account.",
            Missing::DeveloperMode => "To show your notifications, Beckon needs Developer Mode, a switch in Windows' settings.",
            Missing::Restart => "Developer Mode is on. Beckon has to start again once to get access to notifications.",
        }
    }

    /// The name of the button for it.
    pub fn what(self) -> &'static str {
        match self {
            Missing::Install => "Install Beckon",
            Missing::DeveloperMode => "Open that setting",
            Missing::Restart => "Restart Beckon",
        }
    }

    pub fn do_it(self) {
        match self {
            Missing::Install => spawn_installer(),
            Missing::DeveloperMode => crate::apps::open("ms-settings:developers"),
            Missing::Restart => {
                restart_registered();
            }
        }
    }
}

pub fn missing_for_notifications() -> Missing {
    if !running_installed() {
        Missing::Install
    } else if !developer_mode() {
        Missing::DeveloperMode
    } else {
        Missing::Restart
    }
}

/// Registers the running, installed Beckon with Windows and starts it again:
/// only then can it ask to read notifications. Beckon has to quit for it.
pub fn restart_registered() -> bool {
    let args: &[&str] = if crate::shell::active() {
        &SHELL_ARGS
    } else {
        &[]
    };
    register_and_start(&install_dir(), &installed_exe(), args)
        && crate::app::request_quit_for_update()
}

/// Writes the package manifest and logos and returns the PowerShell that
/// registers them for the exe in `dir`.
fn package_script(dir: &Path) -> Option<String> {
    let content = crate::paths::data_dir().join("package").join("content");
    let _ = std::fs::remove_dir_all(&content);
    std::fs::create_dir_all(content.join("Assets")).ok()?;
    std::fs::write(content.join("AppxManifest.xml"), MANIFEST).ok()?;
    for (name, bytes) in ASSETS {
        let _ = std::fs::write(content.join("Assets").join(name), bytes);
    }
    // Registering over the existing package (a newer manifest version) updates
    // it in place, which keeps permissions such as notification access. Only if
    // that fails is the old registration removed first.
    let m = ps_quote(&content.join("AppxManifest.xml"));
    let d = ps_quote(dir);
    Some(format!(
        "try {{ Add-AppxPackage -Register {m} -ExternalLocation {d} -ForceApplicationShutdown -ErrorAction Stop }} \
         catch {{ Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage; Add-AppxPackage -Register {m} -ExternalLocation {d} }}"
    ))
}

/// Registers the package, then starts `exe`, from a separate hidden PowerShell
/// that this process does not wait for. Replacing the package ends every
/// process that runs with its identity, which can include this installer
/// (when it is a copy that was registered before), so the work must not
/// depend on this process staying alive.
fn register_and_start(dir: &Path, exe: &Path, args: &[&str]) -> bool {
    let Some(script) = package_script(dir) else {
        return false;
    };
    let arg_list = if args.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = args.iter().map(|a| format!("'{a}'")).collect();
        format!(" -ArgumentList {}", quoted.join(","))
    };
    let full = format!(
        "Start-Sleep -Milliseconds 500; {script}; Start-Process -FilePath {}{arg_list}{}",
        ps_quote(exe),
        // Registering ends whatever runs with the package's identity, so the
        // one that watches a new version starts after it too.
        if crate::state::State::load().trial.is_some() {
            format!(
                "; Start-Process -FilePath {} -ArgumentList '{}'",
                ps_quote(&crate::trial::previous_exe()),
                crate::trial::WATCH_ARG
            )
        } else {
            String::new()
        }
    );
    crate::state::State::change(|s| {
        s.package_dir = Some(dir.display().to_string());
        s.package_manifest = Some(manifest_hash());
    });
    powershell_command(&full).spawn().is_ok()
}

/// Apps & features entry, Start menu shortcut and autostart for the installed
/// exe. Returns whether Beckon starts at sign-in.
fn register_entries(dir: &Path, exe: &Path) -> bool {
    // Apps & features.
    let exe_s = exe.display().to_string();
    let size_kb = std::fs::metadata(exe).map_or(0, |m| (m.len() / 1024) as u32);
    set_string(UNINSTALL_KEY, "DisplayName", "Beckon");
    set_string(UNINSTALL_KEY, "DisplayVersion", env!("CARGO_PKG_VERSION"));
    set_string(UNINSTALL_KEY, "Publisher", "Beckon");
    set_string(UNINSTALL_KEY, "DisplayIcon", &exe_s);
    set_string(UNINSTALL_KEY, "InstallLocation", &dir.display().to_string());
    set_string(
        UNINSTALL_KEY,
        "UninstallString",
        &format!("\"{exe_s}\" --uninstall"),
    );
    set_string(
        UNINSTALL_KEY,
        "QuietUninstallString",
        &format!("\"{exe_s}\" --uninstall --quiet"),
    );
    set_dword(UNINSTALL_KEY, "NoModify", 1);
    set_dword(UNINSTALL_KEY, "NoRepair", 1);
    set_dword(UNINSTALL_KEY, "EstimatedSize", size_kb);

    if let Err(e) = create_shortcut(&start_menu_shortcut(), exe) {
        tracing::warn!("start menu shortcut not created: {e}");
    }

    crate::state::State::note_new_user();
    // Start on sign-in, unless turned off in settings.
    let autostart = crate::config::Config::load_usable()
        .general
        .start_with_windows;
    if autostart {
        set_string(RUN_KEY, "Beckon", &format!("\"{exe_s}\""));
    }
    autostart
}

/// The version of the installed copy, as Apps & features shows it.
pub fn installed_version() -> Option<String> {
    get_string(UNINSTALL_KEY, "DisplayVersion")
}

pub fn set_installed_version(version: &str) {
    if !version.is_empty() {
        set_string(UNINSTALL_KEY, "DisplayVersion", version);
    }
}

/// Copies a file and waits until it is on the disk, so that a power cut can't
/// leave an empty or half one under a name that is used next.
pub fn copy_flushed(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to)?;
    std::fs::OpenOptions::new().write(true).open(to)?.sync_all()
}

/// Puts a copy of `new` in the place of `exe`, also while that one runs: a
/// running exe can't be overwritten, but it can be renamed. The one moved
/// aside is deleted now or at a later start. The copy is made first, so that
/// only two renames lie between the old program and the new one.
pub fn swap_exe(new: &Path, exe: &Path) -> Result<(), String> {
    let old = exe.with_file_name(format!("beckon.old-{}.exe", std::process::id()));
    let copy = exe.with_file_name(format!("beckon.new-{}.exe", std::process::id()));
    let failed = |e| format!("could not copy Beckon to {}: {e}", exe.display());
    if let Err(e) = copy_flushed(new, &copy) {
        let _ = std::fs::remove_file(&copy);
        return Err(failed(e));
    }
    let moved = exe.exists();
    if moved {
        if let Err(e) = std::fs::rename(exe, &old) {
            let _ = std::fs::remove_file(&copy);
            return Err(format!("could not move the running Beckon aside: {e}"));
        }
    }
    if let Err(e) = std::fs::rename(&copy, exe) {
        if moved {
            let _ = std::fs::rename(&old, exe);
        }
        let _ = std::fs::remove_file(&copy);
        return Err(failed(e));
    }
    // Only works when it doesn't run.
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Starts Beckon as the shell of a session that is already running.
const SHELL_ARGS: [&str; 2] = ["--shell", "--session"];

/// Who starts the new version.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Starts {
    /// It has been started, or Windows did.
    Now,
    /// The hidden PowerShell that registers the package first, which takes a while.
    Helper,
    /// The Beckon that runs didn't quit: the new exe is in place for its next start.
    Later,
}

const LATER: &str = "Beckon did not quit; the update applies the next time it starts";

/// The update while Beckon is the shell. The running exe can't be overwritten,
/// and Windows may restart the shell (from the same path) the moment it exits,
/// so: move the running exe aside (allowed for a running exe), put the new one
/// in its place, then ask the running Beckon to exit for the update, which it
/// does without bringing Explorer back. Whichever starts the shell next, the
/// updater or Windows, starts the new version. The moved-aside copy is deleted
/// at the next start.
fn update_shell(me: &Path, dir: &Path, exe: &Path) -> Result<Starts, String> {
    tracing::info!("updating while Beckon is the shell");
    // Beckon may be running from somewhere else, with nothing installed yet.
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    swap_exe(me, exe)?;
    register_entries(dir, exe);

    wait_stopped(crate::app::request_quit_for_update());
    if crate::app::find_running().is_some() {
        // Still there after 15 s: the new exe is in place, so it is the next one
        // that starts; leave this one running rather than end the shell.
        return Ok(Starts::Later);
    }
    if developer_mode() && !package_current(dir) && register_and_start(dir, exe, &SHELL_ARGS) {
        tracing::info!("package helper starts the new shell Beckon");
        return Ok(Starts::Helper);
    }
    // Windows may restart the shell by itself; give it a moment, then start it
    // here. If both start, the second one sees the first and exits.
    let up = {
        let start = Instant::now();
        loop {
            if crate::app::find_running().is_some() {
                break true;
            }
            if start.elapsed() >= Duration::from_secs(5) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    if up {
        tracing::info!("Windows restarted the shell (new version)");
    } else {
        std::process::Command::new(exe)
            .args(SHELL_ARGS)
            .spawn()
            .map_err(|e| format!("updated, but could not start Beckon: {e}"))?;
        tracing::info!("started the new Beckon as the shell");
    }
    Ok(Starts::Now)
}

/// Deletes copies an update moved aside while Beckon was the shell, and the
/// previous version once the new one is there to stay.
pub fn remove_old_copies() {
    let on_trial = crate::state::State::load().trial.is_some();
    let Ok(entries) = std::fs::read_dir(install_dir()) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        let previous = name == "beckon.previous.exe" && !on_trial;
        let left = name.starts_with("beckon.old-") || name.starts_with("beckon.new-");
        if previous || (left && name.ends_with(".exe")) {
            match std::fs::remove_file(e.path()) {
                Ok(()) => tracing::info!(file = %name, "removed the pre-update copy"),
                Err(err) => tracing::debug!(file = %name, "pre-update copy still in use: {err}"),
            }
        }
    }
}

// ---------- Install / uninstall ----------

/// `beckon --update --checked [--at-start shell|taskbar]`: Beckon updates
/// itself to this exe. Like [`install`], but the version before stays until
/// this one has shown that it works (see `trial`).
///
/// `at_start` is for an installed Beckon that has just been started and waits
/// for this to finish instead of coming up: whether it is the shell.
pub fn self_update(at_start: Option<bool>) -> Result<(), String> {
    let shell = at_start.unwrap_or_else(|| {
        crate::app::find_running().is_some() && crate::taskbar::explorer_primary().is_none()
    });
    crate::trial::begin(shell)?;
    let done = match at_start {
        Some(shell) => install_at_start(shell),
        None => put_in_place(true),
    };
    if done.is_ok()
        || same_file(
            &std::env::current_exe().unwrap_or_default(),
            &installed_exe(),
        )
    {
        // Once the exe is replaced, the trial goes on whatever else failed.
        crate::trial::start_watch(done == Ok(Starts::Helper));
        return started(done);
    }
    // The version before goes on, also if the copy stopped halfway.
    let previous = crate::trial::previous_exe();
    if previous.exists() && !same_file(&previous, &installed_exe()) {
        if let Err(e) = swap_exe(&previous, &installed_exe()) {
            tracing::error!("could not put the previous version back: {e}");
        }
    }
    crate::trial::cancel();
    if at_start.is_none() && crate::app::find_running().is_none() {
        let args: &[&str] = if shell {
            &["--shell", "--session"]
        } else {
            &[]
        };
        let _ = std::process::Command::new(installed_exe())
            .args(args)
            .spawn();
    }
    started(done)
}

/// For the caller, an update that has to wait is an error to show.
fn started(done: Result<Starts, String>) -> Result<(), String> {
    match done? {
        Starts::Later => Err(LATER.into()),
        Starts::Now | Starts::Helper => Ok(()),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let a = std::fs::read(a).ok();
    a.is_some() && a == std::fs::read(b).ok()
}

/// Nothing runs yet but the Beckon that waits for this one.
fn install_at_start(shell: bool) -> Result<Starts, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let (dir, exe) = (install_dir(), installed_exe());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    swap_exe(&me, &exe)?;
    register_entries(&dir, &exe);
    // As Windows started the one that waits, so that the startup apps start.
    let args: &[&str] = if shell { &["--shell"] } else { &[] };
    // Only what the state says: asking Windows takes seconds during sign-in.
    let state = crate::state::State::load();
    let same = state.package_manifest.as_deref() == Some(&*manifest_hash());
    if developer_mode() && !same && register_and_start(&dir, &exe, args) {
        return Ok(Starts::Helper);
    }
    std::process::Command::new(&exe)
        .args(args)
        .spawn()
        .map(|_| Starts::Now)
        .map_err(|e| format!("updated, but could not start Beckon: {e}"))
}

/// Installs (or updates) this exe for the current user and starts it.
/// `quiet` skips the closing message (the first-run offer already asked).
pub fn install(quiet: bool) -> Result<(), String> {
    // Installed by hand: nothing to go back to by itself.
    crate::trial::cancel();
    started(put_in_place(quiet))
}

fn put_in_place(quiet: bool) -> Result<Starts, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = install_dir();
    let exe = installed_exe();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    // Beckon running with no Explorer taskbar around: it is the shell.
    if !same_path(&me, &exe)
        && crate::app::find_running().is_some()
        && crate::taskbar::explorer_primary().is_none()
    {
        return update_shell(&me, &dir, &exe);
    }
    stop_running();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    if !same_path(&me, &exe) {
        // Another program, such as a virus scanner, can hold it for a moment.
        let mut tries = 0;
        loop {
            match swap_exe(&me, &exe) {
                Ok(()) => break,
                // Up to 15 s: as long as the guard gives Beckon to exit.
                Err(e) if tries < 60 => {
                    tries += 1;
                    tracing::warn!("copy failed, retrying: {e}");
                    std::thread::sleep(Duration::from_millis(250));
                }
                Err(e) => return Err(e),
            }
        }
    }

    let autostart = register_entries(&dir, &exe);

    // Notification access needs the package registered for the installed path.
    // Re-registering ends processes with the package's identity (maybe this
    // one), so when it is needed a detached helper does it and starts Beckon.
    let package = developer_mode();
    let helper = package && !package_current(&dir) && register_and_start(&dir, &exe, &[]);
    tracing::info!(path = %exe.display(), package, helper, "installed");
    if !helper {
        std::process::Command::new(&exe)
            .spawn()
            .map_err(|e| format!("installed, but could not start Beckon: {e}"))?;
    }
    // Someone new gets the welcome instead.
    if !quiet && crate::state::State::load().welcome.is_none() {
        let mut text = format!(
            "Beckon is installed in {} and is running now.{}",
            dir.display(),
            if autostart {
                " It starts when you sign in."
            } else {
                ""
            }
        );
        if !package {
            text.push_str("\n\nTo see notifications in Beckon too, click the bell on its bar.");
        }
        message(&text, Kind::Info);
    }
    Ok(if helper { Starts::Helper } else { Starts::Now })
}

/// `beckon --uninstall`: quits Beckon (which brings the Windows taskbar back),
/// removes autostart, the Apps & features entry, the shortcut and the package,
/// and deletes the installed files. Asks whether to keep settings; `quiet`, as
/// other programs that uninstall it ask for, keeps them without a question.
pub fn uninstall(quiet: bool) {
    if !quiet
        && !message(
            "Uninstall Beckon? The Windows taskbar comes back.",
            Kind::Question,
        )
    {
        return;
    }
    stop_running();
    // In case Beckon was not running cleanly, make sure the taskbar is back.
    let mut state = crate::state::State::load();
    if state.taskbar_hidden {
        crate::taskbar::restore(&mut state);
    }
    delete_value(RUN_KEY, "Beckon");
    if shell_at_sign_in() {
        delete_value(WINLOGON_KEY, "Shell");
    }
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, UNINSTALL_KEY);
    }
    let _ = std::fs::remove_file(start_menu_shortcut());
    let _ = std::fs::remove_file(restore_script());
    powershell(
        "Get-AppxPackage -Name 'Beckon' | Remove-AppxPackage",
        Duration::from_secs(60),
    );

    let keep = quiet
        || message(
            "Keep your Beckon settings, pins and zones? Choose No to delete them.",
            Kind::Question,
        );
    if !keep {
        let _ = std::fs::remove_dir_all(crate::paths::config_dir());
        delete_data(&crate::paths::data_dir());
    }

    if !quiet {
        message("Beckon has been removed.", Kind::Info);
    }
    // This exe may be the installed one: the folder can only go once it has
    // exited, so this comes after the message, right before the end.
    let dir = install_dir();
    if dir.exists() {
        let _ = std::process::Command::new(crate::util::system_program("cmd.exe"))
            .raw_arg(delete_command(&dir))
            // Where its own tools are, and not in the folder it deletes.
            .current_dir(crate::util::system_dir())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

/// Deletes what Beckon keeps in its data folder: copies of the settings, what
/// search learned, logs. Not the symbol files of releases built on this PC,
/// which can't be made again.
fn delete_data(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        if name == "releases" || name == "symbols" {
            continue;
        }
        let path = e.path();
        // One that is in use must not keep the others.
        let gone = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = gone {
            tracing::warn!("{} not deleted: {e}", path.display());
        }
    }
    // Only if nothing is left in it.
    let _ = std::fs::remove_dir(dir);
}

/// cmd.exe's arguments to delete `dir` in two seconds, and again for as long as
/// something still uses it, up to a minute: after Beckon was the shell, its
/// helper runs until Explorer is up. Stops once it is gone, or it would delete
/// a Beckon installed again right after. Passed as they are: cmd doesn't
/// understand the \" that Rust puts around quoted arguments.
fn delete_command(dir: &Path) -> String {
    let dir = dir.display();
    // Each try is inside the `if` of the one before it.
    let tries = [2, 5, 10, 20, 30].map(|seconds| {
        format!(
            "ping 127.0.0.1 -n {} > nul & rmdir /s /q \"{dir}\"",
            seconds + 1
        )
    });
    let tries = tries.join(&format!(" & if exist \"{dir}\" "));
    format!("/d /s /c \"{tries}\"")
}

/// First run from somewhere else: offer to install. Returns true if Beckon was
/// installed (and started from its new place), so this process should exit.
pub fn offer_on_first_run() -> bool {
    if running_installed() || is_dev_build() {
        return false;
    }
    let state = crate::state::State::load();
    let updating = is_installed();
    if state.install_declined && !updating {
        return false;
    }
    let installed = installed_version().unwrap_or_default();
    let older = format!("This is Beckon {}, which is older than the installed {installed}. Go back to it? Your settings, pins and zones are kept.", env!("CARGO_PKG_VERSION"));
    let text = if updating && crate::update::is_newer(&installed, env!("CARGO_PKG_VERSION")) {
        &older
    } else if updating {
        "Update the installed Beckon with this version? Your settings, pins and zones are kept."
    } else {
        "Install Beckon for your account?\n\nIt is copied to your user folder, starts when you sign in, and can be removed from Apps & features. Choose No to just run it from here."
    };
    if !message(text, Kind::Question) {
        if !updating {
            crate::state::State::change(|s| s.install_declined = true);
        }
        return false;
    }
    match install(false) {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("install failed: {e}");
            message(
                &format!("Beckon could not be installed: {e}"),
                Kind::Warning,
            );
            false
        }
    }
}

/// A message with a warning icon.
pub fn show_message(text: &str) {
    message(text, Kind::Warning);
}

pub fn show_error(text: &str) {
    message(
        &format!("Beckon could not be installed: {text}"),
        Kind::Warning,
    );
}

/// Starts `beckon --install` from this exe (used by the settings button).
pub fn spawn_installer() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::process::Command::new(me).arg("--install").spawn();
    }
}

/// Starts `beckon --uninstall` from the installed exe.
pub fn spawn_uninstaller() {
    let _ = std::process::Command::new(installed_exe())
        .arg("--uninstall")
        .spawn();
}

// ---------- Beckon as the shell at sign-in ----------

/// The account's own shell setting (HKCU ... Winlogon\Shell), if any.
fn user_shell() -> Option<String> {
    get_string(WINLOGON_KEY, "Shell")
}

/// True when Windows starts Beckon instead of Explorer when this account signs in.
pub fn shell_at_sign_in() -> bool {
    user_shell().is_some_and(|s| s.to_lowercase().contains("beckon"))
}

/// `%USERPROFILE%\restore-explorer-shell.cmd`: puts Explorer back as the
/// sign-in shell and starts it. Run it from Task Manager (Run new task) if
/// ever needed.
pub fn restore_script() -> PathBuf {
    crate::paths::env_folder("USERPROFILE").join("restore-explorer-shell.cmd")
}

const RESTORE_SCRIPT: &str = "@echo off\r\n\
rem Puts Explorer back as the Windows shell for this account (undoes Beckon's \"Sign in to Beckon\").\r\n\
reg delete \"HKCU\\Software\\Microsoft\\Windows NT\\CurrentVersion\\Winlogon\" /v Shell /f\r\n\
set B=%LOCALAPPDATA%\\Programs\\Beckon\\beckon.exe\r\n\
if exist \"%B%\" \"%B%\" --explorer\r\n\
timeout /t 8 /nobreak >nul\r\n\
tasklist /fi \"imagename eq explorer.exe\" | find /i \"explorer.exe\" >nul && exit /b\r\n\
taskkill /im beckon.exe /f >nul 2>&1\r\n\
taskkill /im ShellAppRuntime.exe /f >nul 2>&1\r\n\
start \"\" %SystemRoot%\\explorer.exe\r\n";

/// Turns "Sign in to Beckon" on or off. Only the installed copy can be the
/// shell (its path does not change with updates).
pub fn set_shell_at_sign_in(on: bool) -> Result<(), String> {
    if !on {
        if shell_at_sign_in() {
            delete_value(WINLOGON_KEY, "Shell");
            tracing::info!("sign-in shell: Explorer");
        }
        return Ok(());
    }
    if !is_installed() {
        return Err("Install Beckon first (Settings > About and help).".into());
    }
    if let Some(other) = user_shell().filter(|s| !s.to_lowercase().contains("beckon")) {
        return Err(format!(
            "This account already has another shell set: {other}"
        ));
    }
    let _ = std::fs::write(restore_script(), RESTORE_SCRIPT);
    let cmd = format!("\"{}\" --shell", installed_exe().display());
    set_string(WINLOGON_KEY, "Shell", &cmd);
    if user_shell().as_deref() != Some(cmd.as_str()) {
        return Err("Windows did not accept the setting.".into());
    }
    tracing::info!(%cmd, "sign-in shell: Beckon");
    Ok(())
}

/// Names what Beckon will start at sign-in, before it does so for the first time.
fn offer_startup_list() {
    let done = "Done. Beckon is your shell from your next sign-in.";
    let off = crate::config::Config::load_usable().startup.off;
    let apps = crate::startup::starting(&off);
    let running = crate::app::find_running();
    let (true, Some(beckon)) = (!apps.is_empty(), running) else {
        message(done, Kind::Info);
        return;
    };
    if message(
        &format!(
            "{done}\n\nIt will then start these apps:\n{}\n\nDo you want to turn any of them off now? You can also do it later in Settings > Sign-in and shell.",
            name_some(&apps, 20)
        ),
        Kind::Question,
    ) {
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::*;
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            crate::util::post(beckon, crate::app::WM_BECKON_STARTUP_APPS, 0, 0);
        }
    }
}

/// "a, b and 3 more".
fn name_some(names: &[String], most: usize) -> String {
    match names.len().saturating_sub(most) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names[..most].join(", ")),
    }
}

/// `beckon --shell-on` / `--shell-off`, and the Settings button: asks first.
pub fn toggle_shell_at_sign_in(on: bool) {
    let text = if on {
        format!(
            "Start Beckon instead of Explorer every time you sign in?\n\n\
             Settings, Store apps, tray icons, notifications and your startup apps keep working. The desktop is plain black; Settings > Sign-in and shell can show your wallpaper and icons.\n\n\
             Ways back: Ctrl+Win+Alt+E (this sign-in), Settings > Sign-in and shell, or {} from Task Manager (Ctrl+Shift+Esc, Run new task). If Beckon fails to start twice in a row, Explorer comes back by itself.",
            restore_script().display()
        )
    } else {
        "Go back to Explorer when you sign in? This sign-in stays as it is.".to_string()
    };
    if !message(&text, Kind::Question) {
        return;
    }
    let result = set_shell_at_sign_in(on);
    if let Some(beckon) = crate::app::find_running() {
        // Open Settings show it.
        crate::util::post(beckon, crate::app::WM_BECKON_SHELL_SET, 0, 0);
    }
    match result {
        Ok(()) if on => offer_startup_list(),
        Ok(()) => {
            message(
                "Done. Explorer is your shell from your next sign-in.",
                Kind::Info,
            );
        }
        Err(e) => show_message(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_the_program_or_leaves_it() {
        let dir = std::env::temp_dir().join(format!("beckon-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (new, exe) = (dir.join("download.exe"), dir.join("beckon.exe"));
        std::fs::write(&new, "new").unwrap();
        // Nothing installed yet, then over an older one.
        swap_exe(&new, &exe).unwrap();
        std::fs::write(&exe, "old").unwrap();
        swap_exe(&new, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        // Nothing to copy: the installed one stays.
        assert!(swap_exe(&dir.join("gone.exe"), &exe).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deletes_the_folder_once_it_is_free() {
        let dir = std::env::temp_dir().join(format!("beckon it's & {}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a").join("b.txt"), "x").unwrap();
        // Something still uses it at the first try.
        use std::os::windows::fs::OpenOptionsExt;
        let used = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("a").join("b.txt"))
            .unwrap();
        let begun = std::time::Instant::now();
        let mut run = std::process::Command::new(crate::util::system_program("cmd.exe"))
            .raw_arg(delete_command(&dir))
            .current_dir(crate::util::system_dir())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));
        assert!(dir.join("a").join("b.txt").exists());
        drop(used);
        run.wait().unwrap();
        // And it stops there.
        assert!(begun.elapsed().as_secs() < 30);
        assert!(!dir.exists());
    }

    #[test]
    fn deletes_the_data_but_not_the_symbols() {
        let dir = std::env::temp_dir().join(format!("beckon-data-{}", std::process::id()));
        for d in ["backups", "releases"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::write(dir.join(d).join("a"), "x").unwrap();
        }
        std::fs::write(dir.join("opened.toml"), "x").unwrap();
        delete_data(&dir);
        assert!(!dir.join("backups").exists());
        assert!(!dir.join("opened.toml").exists());
        assert!(dir.join("releases").join("a").exists());
        std::fs::remove_dir_all(dir.join("releases")).unwrap();
        delete_data(&dir);
        assert!(!dir.exists());
    }
}
