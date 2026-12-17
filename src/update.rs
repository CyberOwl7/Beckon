//! Checks GitHub for a newer Beckon release, once a day.
//!
//! It only tells you: the Beckon button gets a small dot, and its right-click
//! menu and the Settings About page offer "Update". Clicking Update downloads
//! the release's .exe and runs it with `--update`, which replaces the
//! installed copy and restarts Beckon. Nothing installs on its own.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const REPO: &str = "CyberOwl7/Beckon";
/// Posted to the main window when a check finds something new (or fails, when asked).
pub const WM_BECKON_UPDATE: u32 = WM_APP + 43;
const DAY: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub exe_url: Option<String>,
}

static AVAILABLE: Mutex<Option<Release>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// The newer release found by the last check, if any.
pub fn available() -> Option<Release> {
    AVAILABLE.lock().ok()?.clone()
}

pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok()?.clone()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Checks if the last check is a day old (or `force`), on a background thread.
pub fn check(notify: HWND, force: bool) {
    let mut state = crate::state::State::load();
    if !force && now().saturating_sub(state.last_update_check) < DAY {
        return;
    }
    state.last_update_check = now();
    state.save();
    let notify = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("beckon-update".into())
        .spawn(move || {
            let result = latest();
            let found = match result {
                Ok(r) => {
                    if let Ok(mut e) = LAST_ERROR.lock() {
                        *e = None;
                    }
                    let newer = is_newer(&r.version, env!("CARGO_PKG_VERSION"));
                    tracing::info!(latest = %r.version, newer, "update check");
                    if let Ok(mut a) = AVAILABLE.lock() {
                        *a = newer.then_some(r);
                    }
                    newer
                }
                Err(e) => {
                    tracing::warn!("update check failed: {e}");
                    if let Ok(mut le) = LAST_ERROR.lock() {
                        *le = Some(e);
                    }
                    false
                }
            };
            if found || force {
                unsafe {
                    let _ = PostMessageW(
                        Some(crate::util::isize_to_hwnd(notify)),
                        WM_BECKON_UPDATE,
                        WPARAM(force as usize),
                        LPARAM(0),
                    );
                }
            }
        });
}

/// "v1.2.3" > "1.2.0"? Compares dot-separated numbers; ignores a leading v and suffixes.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parse(candidate), parse(current));
    for i in 0..3 {
        let (x, y) = (
            a.get(i).copied().unwrap_or(0),
            b.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return x > y;
        }
    }
    false
}

fn latest() -> Result<Release, String> {
    let body = https_get(&format!("/repos/{REPO}/releases/latest"), "api.github.com")?;
    let v: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("bad reply from GitHub: {e}"))?;
    let version = v["tag_name"].as_str().unwrap_or_default().to_string();
    if version.is_empty() {
        return Err("no releases yet".into());
    }
    let url = v["html_url"].as_str().unwrap_or_default().to_string();
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let exe_url = assets
        .iter()
        .filter_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            let link = a["browser_download_url"].as_str()?;
            name.ends_with(".exe")
                .then(|| (name.contains("beckon"), link.to_string()))
        })
        .max_by_key(|(named, _)| *named)
        .map(|(_, l)| l);
    Ok(Release {
        version,
        url,
        exe_url,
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

/// HTTPS GET of `path` on `host`, following redirects. Returns the body.
pub(crate) fn https_get(path: &str, host: &str) -> Result<Vec<u8>, String> {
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

/// Splits "https://host/path" into (host, path).
fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    Some((host.to_string(), format!("/{path}")))
}

/// Downloads the release and starts it with `--update`. Runs on a background
/// thread; shows an error box if something goes wrong.
pub fn install(r: Release) {
    let _ = std::thread::Builder::new()
        .name("beckon-update-install".into())
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let Some(url) = r.exe_url.clone() else {
                    crate::apps::open(&r.url);
                    return Ok(());
                };
                let (host, path) = split_url(&url).ok_or("bad download link")?;
                let bytes = https_get(&path, &host)?;
                if bytes.len() < 100_000 || &bytes[..2] != b"MZ" {
                    return Err("the download isn't a Windows program".into());
                }
                let dir = std::env::temp_dir().join("Beckon-update");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let exe = dir.join("beckon.exe");
                std::fs::write(&exe, &bytes).map_err(|e| e.to_string())?;
                std::process::Command::new(&exe)
                    .arg("--update")
                    .spawn()
                    .map_err(|e| e.to_string())?;
                Ok(())
            })();
            if let Err(e) = result {
                tracing::error!("update failed: {e}");
                crate::install::show_message(&format!("Beckon could not update: {e}"));
            }
        });
}
