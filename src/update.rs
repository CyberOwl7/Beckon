//! Checks GitHub for a newer Beckon release, once a day.
//!
//! What happens with one is up to the "Updates" setting (Beckon asks once).
//! "Tell me": the Beckon button gets a small dot, and its right-click menu and
//! the Settings About page offer "Update". "Install automatically": Beckon
//! downloads it, and installs it when nobody has used the PC for a while or at
//! the next start.
//!
//! A release is Beckon's exe and a signature of it, made on the publisher's PC
//! by scripts/_publish.ps1. Beckon only installs what fits the public key in
//! packaging/update-key.txt or the spare one there. The new exe then runs with
//! `--update --checked`, which replaces the installed copy and restarts Beckon
//! (see `install` and `trial`).

use std::ffi::c_void;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer, WM_APP};

use crate::config::Updates;
use crate::state::State;

pub const REPO: &str = "CyberOwl7/Beckon";
/// Posted to the main window when a check finds something new (or fails, when asked).
pub const WM_BECKON_UPDATE: u32 = WM_APP + 43;
const DAY: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub exe_url: Option<String>,
    /// Where the signature of the exe is.
    pub sig_url: Option<String>,
}

impl Release {
    /// "1.2.3", without the tag's v.
    fn number(&self) -> &str {
        self.version.trim_start_matches(['v', 'V'])
    }
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
const KEY_FILE: &str = include_str!("../packaging/update-key.txt");
/// WM_BECKON_UPDATE's wParam: only show it, don't go on by yourself. Sent
/// after a download failed, which is tried again after the next check.
const SHOW_ONLY: usize = 2;
/// How long nobody used the PC before an update may restart Beckon.
const AWAY_MS: u32 = 5 * 60 * 1000;
/// How often to look whether that is so, once an update waits.
const LOOK_AGAIN_MS: u32 = 60_000;
/// The most bytes to take: of an answer to a question, of a program and of a
/// signature. Far more than any of them has.
pub(crate) const MOST_JSON: usize = 4 << 20;
const MOST_EXE: usize = 100 << 20;
const MOST_SIG: usize = 64 << 10;
static DOWNLOADING: AtomicBool = AtomicBool::new(false);

static AVAILABLE: Mutex<Option<Release>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// The newer release found by the last check, if any.
pub fn available() -> Option<Release> {
    AVAILABLE.lock().ok()?.clone()
}

pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok()?.clone()
}

fn set_last_error(e: Option<String>) {
    if let Ok(mut last) = LAST_ERROR.lock() {
        *last = e;
    }
}

/// Checks if the last check is a day old (or `force`), on a background thread.
pub fn check(notify: HWND, force: bool) {
    let state = State::load();
    if !force && crate::util::now_secs().saturating_sub(state.last_update_check) < DAY {
        return;
    }
    let notify = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("beckon-update".into())
        .spawn(move || {
            let result = latest();
            let found = match result {
                Ok(r) => {
                    // Only now: a failed check is tried again at the next chance.
                    State::change(|s| s.last_update_check = crate::util::now_secs());
                    set_last_error(None);
                    let newer = is_newer(&r.version, VERSION);
                    tracing::info!(latest = %r.version, newer, "update check");
                    if let Ok(mut a) = AVAILABLE.lock() {
                        *a = newer.then_some(r);
                    }
                    newer
                }
                Err(e) => {
                    tracing::warn!("update check failed: {e}");
                    set_last_error(Some(e));
                    false
                }
            };
            if found || force {
                crate::util::post(crate::util::isize_to_hwnd(notify), WM_BECKON_UPDATE, 0, 0);
            }
        });
}

/// "v1.2.3" > "1.2.0"? Compares dot-separated numbers; ignores a leading v and suffixes.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| {
        let mut parts = s
            .trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '+'])
            .map(|p| p.parse::<u64>().unwrap_or(0));
        [(); 3].map(|()| parts.next().unwrap_or(0))
    };
    parse(candidate) > parse(current)
}

fn latest() -> Result<Release, String> {
    let body = https_get(
        &format!("/repos/{REPO}/releases/latest"),
        "api.github.com",
        MOST_JSON,
    )?;
    let v: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("bad reply from GitHub: {e}"))?;
    let version = v["tag_name"].as_str().unwrap_or_default().to_string();
    if version.is_empty() {
        return Err("no releases yet".into());
    }
    let url = v["html_url"].as_str().unwrap_or_default().to_string();
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let link = |end: &str| {
        assets
            .iter()
            .filter_map(|a| {
                let name = a["name"].as_str()?.to_lowercase();
                let link = a["browser_download_url"].as_str()?;
                name.ends_with(end)
                    .then(|| (name.starts_with("beckon"), link.to_string()))
            })
            .max_by_key(|(named, _)| *named)
            .map(|(_, link)| link)
    };
    Ok(Release {
        exe_url: link(".exe"),
        sig_url: link(".exe.sig"),
        version,
        url,
    })
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// HTTPS GET of `path` on `host`, following redirects. Returns the body, or an
/// error if it is longer than `most` bytes.
pub(crate) fn https_get(path: &str, host: &str, most: usize) -> Result<Vec<u8>, String> {
    unsafe {
        let session = Handle(WinHttpOpen(
            &HSTRING::from(concat!("Beckon/", env!("CARGO_PKG_VERSION"))),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("could not start WinHTTP".into());
        }
        let conn = Handle(WinHttpConnect(session.0, &HSTRING::from(host), 443, 0));
        if conn.0.is_null() {
            return Err(format!("could not reach {host}"));
        }
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            &HSTRING::from("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err("could not open the request".into());
        }
        let headers: Vec<u16> = "Accept: application/vnd.github+json, application/octet-stream\r\n"
            .encode_utf16()
            .collect();
        WinHttpSendRequest(req.0, Some(&headers), None, 0, 0, 0).map_err(|e| e.to_string())?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|e| e.to_string())?;
        let mut status = 0u32;
        let mut len = 4u32;
        let mut index = 0u32;
        let _ = WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut len,
            &mut index,
        );
        let mut body = Vec::new();
        loop {
            let mut avail = 0u32;
            WinHttpQueryDataAvailable(req.0, &mut avail).map_err(|e| e.to_string())?;
            if avail == 0 {
                break;
            }
            let start = body.len();
            if start + avail as usize > most {
                return Err(format!("{host} sent more than expected"));
            }
            body.resize(start + avail as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(
                req.0,
                body[start..].as_mut_ptr() as *mut c_void,
                avail,
                &mut read,
            )
            .map_err(|e| e.to_string())?;
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }
        match status {
            200 => Ok(body),
            404 if host == "api.github.com" => Err("no releases yet".into()),
            s => Err(format!("{host} answered {s}")),
        }
    }
}

/// Hosts an update may be downloaded from: GitHub's release links and the
/// storage they redirect to.
const DOWNLOAD_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Lowercase hex SHA-256 of `bytes` (Windows' CNG).
fn sha256_hex(bytes: &[u8]) -> Option<String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, bytes, &mut out) };
    status
        .is_ok()
        .then(|| out.iter().map(|b| format!("{b:02x}")).collect())
}

/// The lines of `text` that are `bytes` bytes in hex.
fn hex_lines(text: &str, bytes: usize) -> impl Iterator<Item = Vec<u8>> + '_ {
    text.lines().map(str::trim).filter_map(move |l| {
        if l.len() != bytes * 2 || !l.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        (0..bytes)
            .map(|i| u8::from_str_radix(&l[i * 2..i * 2 + 2], 16).ok())
            .collect()
    })
}

/// What the publisher signs: the version is in it, so that an older release
/// can't be passed off as a new one. Keep in step with scripts/_publish.ps1.
fn signed_text(version: &str, sha256: &str) -> String {
    format!("Beckon {version} {sha256}")
}

/// Checks an ECDSA P-256 signature (r and s) of `text` with the public key (x and y).
fn signature_fits(key: &[u8], text: &str, signature: &[u8]) -> bool {
    use windows::Win32::Security::Cryptography::*;
    // BCRYPT_ECCKEY_BLOB: "ECS1", the size of x and y, then both.
    let mut blob = BCRYPT_ECDSA_PUBLIC_P256_MAGIC.to_le_bytes().to_vec();
    blob.extend_from_slice(&32u32.to_le_bytes());
    blob.extend_from_slice(key);
    let mut hash = [0u8; 32];
    unsafe {
        let hashed = BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, text.as_bytes(), &mut hash);
        let mut h = BCRYPT_KEY_HANDLE::default();
        let read = BCryptImportKeyPair(
            BCRYPT_ECDSA_P256_ALG_HANDLE,
            None,
            BCRYPT_ECCPUBLIC_BLOB,
            &mut h,
            &blob,
            0,
        );
        if hashed.is_err() || read.is_err() {
            return false;
        }
        let fits = BCryptVerifySignature(h, None, &hash, signature, BCRYPT_FLAGS(0)).is_ok();
        let _ = BCryptDestroyKey(h);
        fits
    }
}

/// Checks a downloaded update against its signature. Any key in the file will
/// do: the spare one signs when the first is lost or was stolen.
fn verify(bytes: &[u8], version: &str, signature: &str, key_file: &str) -> Result<(), String> {
    if bytes.len() < 100_000 || &bytes[..2] != b"MZ" {
        return Err("the download isn't a Windows program".into());
    }
    let mut keys = hex_lines(key_file, 64).peekable();
    if keys.peek().is_none() {
        return Err("this build has no key to check updates with".into());
    }
    let signature = hex_lines(signature, 64)
        .next()
        .ok_or("the release's signature can't be read")?;
    let hash = sha256_hex(bytes).ok_or("could not compute the download's checksum")?;
    let text = signed_text(version, &hash);
    if !keys.any(|key| signature_fits(&key, &text, &signature)) {
        return Err("the download doesn't fit its signature, so it wasn't installed".into());
    }
    Ok(())
}

/// Splits "https://host/path" into (host, path).
fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    Some((host.to_string(), format!("/{path}")))
}

fn download(url: &str, most: usize) -> Result<Vec<u8>, String> {
    let (host, path) = split_url(url).ok_or("bad download link")?;
    if !DOWNLOAD_HOSTS.contains(&host.to_ascii_lowercase().as_str()) {
        return Err(format!("the download link points outside GitHub ({host})"));
    }
    https_get(&path, &host, most)
}

fn staged_exe() -> PathBuf {
    crate::paths::data_dir().join("update").join("beckon.exe")
}

fn staged_sig() -> PathBuf {
    staged_exe().with_extension("exe.sig")
}

/// The version that is downloaded and waits, if it is newer than this one.
fn staged() -> Option<String> {
    State::load()
        .staged_update
        .filter(|v| is_newer(v, VERSION) && staged_exe().exists())
}

/// Checks the downloaded files again: they were on the disk for a while.
fn staged_is_good(version: &str) -> Result<(), String> {
    let exe = std::fs::read(staged_exe()).map_err(|e| e.to_string())?;
    let sig = std::fs::read_to_string(staged_sig()).map_err(|e| e.to_string())?;
    verify(&exe, version, &sig, KEY_FILE)
}

/// Whether the new exe starts at all on this PC, and is the version it says.
fn starts(exe: &Path, version: &str) -> Result<(), String> {
    let mut child = std::process::Command::new(exe)
        .arg("--version")
        .stdout(std::process::Stdio::piped())
        .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
        .spawn()
        .map_err(|e| format!("the new version doesn't start: {e}"))?;
    let begun = Instant::now();
    while !matches!(child.try_wait(), Ok(Some(_))) {
        if begun.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            return Err("the new version doesn't start".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    if said.split_whitespace().nth(1) != Some(version) {
        return Err(format!(
            "the new version doesn't start properly (it says {said:?})"
        ));
    }
    Ok(())
}

/// Downloads a release and checks it. It then waits in `staged_exe`.
fn fetch(r: &Release) -> Result<(), String> {
    let (Some(exe), Some(sig)) = (&r.exe_url, &r.sig_url) else {
        return Err("the release has no signed program to download".into());
    };
    let bytes = download(exe, MOST_EXE)?;
    let sig = String::from_utf8_lossy(&download(sig, MOST_SIG)?).into_owned();
    verify(&bytes, r.number(), &sig, KEY_FILE)?;
    if let Some(dir) = staged_exe().parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    State::change(|s| s.staged_update = None);
    std::fs::write(staged_exe(), &bytes).map_err(|e| e.to_string())?;
    std::fs::write(staged_sig(), sig).map_err(|e| e.to_string())?;
    starts(&staged_exe(), r.number())?;
    tracing::info!(version = r.number(), "update downloaded and checked");
    State::change(|s| s.staged_update = Some(r.number().into()));
    Ok(())
}

fn run_staged(args: &[&str]) -> std::io::Result<std::process::Child> {
    std::process::Command::new(staged_exe())
        .args(["--update", "--checked"])
        .args(args)
        .spawn()
}

/// Installs the downloaded version now: it ends this Beckon.
fn install_staged(quiet: bool) -> Result<(), String> {
    let version = staged().ok_or("the downloaded update is gone")?;
    if let Err(e) = staged_is_good(&version) {
        State::change(|s| s.staged_update = None);
        return Err(e);
    }
    tracing::info!(%version, "installing the update");
    let args: &[&str] = if quiet { &["--quiet"] } else { &[] };
    run_staged(args).map(|_| ()).map_err(|e| e.to_string())
}

/// The user asked for it: downloads the release unless that is done, and
/// installs it. Runs on a background thread; shows an error box if something
/// goes wrong.
pub fn install(r: Release) {
    let _ = std::thread::Builder::new()
        .name("beckon-update-install".into())
        .spawn(move || {
            if r.exe_url.is_none() {
                // Nothing to download there: the page says what it is.
                crate::apps::open(&r.url);
                return;
            }
            if DOWNLOADING.swap(true, Ordering::Relaxed) {
                return;
            }
            let ready = staged().as_deref() == Some(r.number());
            let result =
                if ready { Ok(()) } else { fetch(&r) }.and_then(|()| install_staged(false));
            DOWNLOADING.store(false, Ordering::Relaxed);
            say_if_failed(result);
        });
}

fn say_if_failed(result: Result<(), String>) {
    if let Err(e) = result {
        tracing::error!("update failed: {e}");
        crate::install::show_message(&format!("Beckon could not update: {e}"));
    }
}

/// The same with what is downloaded already.
pub fn install_downloaded() {
    say_if_failed(install_staged(false));
}

/// The next step of an automatic update: download it, or install it if nobody
/// is there. Called after a check or a download, when the settings change and,
/// while an update waits, on `timer`.
pub fn go_on(hwnd: HWND, updates: Updates, wparam: WPARAM, timer: usize) {
    unsafe {
        let _ = KillTimer(Some(hwnd), timer);
    }
    if updates != Updates::Auto || wparam.0 == SHOW_ONLY || !crate::install::running_installed() {
        return;
    }
    let skipped = State::load().skipped_update;
    let skipped = |v: &str| skipped.as_deref() == Some(v);
    let waiting = staged().filter(|v| !skipped(v));
    let newer = available().filter(|r| {
        !skipped(r.number()) && waiting.as_ref().is_none_or(|v| is_newer(r.number(), v))
    });
    if let Some(r) = newer {
        fetch_in_background(hwnd, r);
        return;
    }
    if waiting.is_none() {
        return;
    }
    if nobody_there() {
        match install_staged(true) {
            Ok(()) => return,
            Err(e) => tracing::error!("update not installed: {e}"),
        }
    }
    unsafe {
        SetTimer(Some(hwnd), timer, LOOK_AGAIN_MS, None);
    }
}

fn fetch_in_background(notify: HWND, r: Release) {
    if DOWNLOADING.swap(true, Ordering::Relaxed) {
        return;
    }
    let notify = notify.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("beckon-update-fetch".into())
        .spawn(move || {
            let result = fetch(&r);
            DOWNLOADING.store(false, Ordering::Relaxed);
            let failed = result.is_err();
            if let Err(e) = result {
                tracing::warn!("update not downloaded: {e}");
                // The next look (in a few hours) tries again.
                State::change(|s| s.last_update_check = 0);
                set_last_error(Some(e));
            }
            let what = if failed { SHOW_ONLY } else { 0 };
            crate::util::post(
                crate::util::isize_to_hwnd(notify),
                WM_BECKON_UPDATE,
                what,
                0,
            );
        });
    if spawned.is_err() {
        DOWNLOADING.store(false, Ordering::Relaxed);
    }
}

/// Milliseconds since the last key press or mouse move.
fn idle_ms() -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        if !GetLastInputInfo(&mut li).as_bool() {
            return 0;
        }
        // Both are the low half of the same clock.
        (crate::util::now_ms() as u32).wrapping_sub(li.dwTime)
    }
}

/// A restart of Beckon would bother nobody now.
fn nobody_there() -> bool {
    idle_ms() >= AWAY_MS && !crate::gamemode::fullscreen_now() && !crate::app::something_open()
}

/// The installed Beckon was just started: installs a downloaded update before
/// it comes up. True when the new version is running instead of this one.
pub fn install_at_start(shell: bool) -> bool {
    let Some(version) = staged() else {
        return false;
    };
    let state = State::load();
    let auto = crate::config::Config::load_usable().general.updates() == Updates::Auto;
    if !auto
        || state.trial.is_some()
        || state.skipped_update.as_deref() == Some(&*version)
        || crate::app::find_running().is_some()
    {
        return false;
    }
    if let Err(e) = staged_is_good(&version) {
        tracing::error!("downloaded update not installed: {e}");
        State::change(|s| s.staged_update = None);
        return false;
    }
    tracing::info!(%version, "installing the update before starting");
    let what = if shell { "shell" } else { "taskbar" };
    let mut child = match run_staged(&["--quiet", "--at-start", what]) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("could not start the update: {e}");
            return false;
        }
    };
    let begun = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return true,
            Ok(None) if begun.elapsed() < Duration::from_secs(30) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            // Come up as the old version rather than leave the screen empty.
            _ => {
                let _ = child.kill();
                tracing::error!("the update did not work; starting without it");
                // Not at every start: it is downloaded again another day.
                State::change(|s| s.staged_update = None);
                return false;
            }
        }
    }
}

/// The About page's row: title, description and the button.
pub fn about() -> (String, String, &'static str) {
    if let Some(v) = staged() {
        return (
            format!("Beckon {VERSION} — {v} is ready"),
            "Installing it restarts Beckon".into(),
            "Restart Beckon",
        );
    }
    let went_back = State::load().skipped_update;
    if let Some(u) = available() {
        let desc = if DOWNLOADING.load(Ordering::Relaxed) {
            "Downloading it from GitHub…".into()
        } else if went_back.as_deref() == Some(u.number()) {
            "It didn't start properly on this PC, so Beckon went back. Update tries it again".into()
        } else {
            match last_error() {
                Some(e) => format!("Couldn't download it: {e}"),
                None => "Update downloads it from GitHub and restarts Beckon".into(),
            }
        };
        return (
            format!("Beckon {VERSION} — {} is available", u.version),
            desc,
            "Update",
        );
    }
    let desc = match last_error() {
        Some(e) => format!("Couldn't check for updates: {e}"),
        None => "A taskbar for Windows 11".into(),
    };
    (
        format!("Beckon {}", crate::report::BUILD),
        desc,
        "Check for updates",
    )
}

// ---------- The question and the news, on a card ----------

/// Whether something is left to say or ask: then `talk` is called now and then.
pub fn has_to_talk(undecided: bool) -> bool {
    let s = State::load();
    crate::install::running_installed()
        && (s.tell_step_back || (undecided && !s.asked_updates && s.welcome.is_none()))
}

/// Someone is there to see a card, and it is in nobody's way.
pub fn someone_to_tell() -> bool {
    idle_ms() <= 20_000 && !crate::gamemode::fullscreen_now() && !crate::app::something_open()
}

/// Says that Beckon went back to this version, or asks whether to install
/// updates automatically: the question only once ever, whatever the answer.
/// True when a card is up.
pub fn talk() -> bool {
    let state = State::load();
    if state.tell_step_back {
        let bad = state.skipped_update.unwrap_or_default();
        let shown = crate::card::show(
            "Beckon went back to the version before",
            &format!(
                "Beckon {bad} didn't start properly on this PC, so {VERSION} is running again."
            ),
            &["OK"],
            |_| {},
        );
        if shown {
            State::change(|s| s.tell_step_back = false);
        }
        return shown;
    }
    let shown = crate::card::show(
        "Install updates automatically?",
        "Beckon would download new versions from GitHub and install them while you're away from the PC. You can change this in Settings > About and help.",
        &["Yes", "No, just tell me"],
        |which| {
            let auto = which == Some(0);
            tracing::info!(auto, "answer: install updates automatically");
            crate::settings::set_updates(if auto { "auto" } else { "tell" });
        },
    );
    if shown {
        State::change(|s| s.asked_updates = true);
    }
    shown
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            super::sha256_hex(b"abc").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    // Made with .NET as in scripts/_publish.ps1, for "Beckon 1.2.3 <hash>" of
    // the file in `exe`.
    const KEY: &str = "da648ec64786972cfe8f1151450b64b603b299e267c79f7e20e84263691943f1a70fa83ac4b067864991dac0494a6cd3b063aa6bb9ec660dac8fc618d559f6f7";
    const SIG: &str = "be85ec79c35f5d5c99301d5d235071df8b1982e9fe88cdbb0c2d2c97bad5fbb8ce619a2e246b00f202319cd7278abf33ef42cef924f9c6d7d2ee38613a99a2dc";

    fn exe() -> Vec<u8> {
        let mut exe = vec![0u8; 100_000];
        exe[..2].copy_from_slice(b"MZ");
        exe
    }

    #[test]
    fn verify_needs_a_fitting_signature() {
        let good =
            |bytes: &[u8], v: &str, sig: &str, key: &str| super::verify(bytes, v, sig, key).is_ok();
        assert!(good(&exe(), "1.2.3", SIG, KEY));
        assert!(good(
            &exe(),
            "1.2.3",
            &format!("{SIG}\r\n"),
            &format!("Key:\r\n{KEY}\r\n")
        ));
        // The spare key, after another one.
        let other = "11".repeat(64);
        assert!(good(&exe(), "1.2.3", SIG, &format!("{other}\n{KEY}\n")));
        assert!(!good(&exe(), "1.2.3", SIG, &other));
        // An old release under a new number, a changed file, other signatures.
        assert!(!good(&exe(), "1.2.4", SIG, KEY));
        let mut changed = exe();
        changed[5000] = 1;
        assert!(!good(&changed, "1.2.3", SIG, KEY));
        assert!(!good(&exe(), "1.2.3", &"0".repeat(128), KEY));
        assert!(!good(&exe(), "1.2.3", "", KEY));
        assert!(!good(&exe(), "1.2.3", SIG, "No key yet."));
        assert!(!good(b"MZ", "1.2.3", SIG, KEY));
    }

    #[test]
    fn the_key_file_has_a_key_or_says_there_is_none() {
        let key = super::hex_lines(super::KEY_FILE, 64).next();
        assert!(key.is_some() || super::KEY_FILE.starts_with("No key yet"));
    }
}
