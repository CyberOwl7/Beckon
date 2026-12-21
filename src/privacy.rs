//! Which apps are using the microphone or camera right now.
//!
//! Windows records each app's use under
//! `HKCU\...\CapabilityAccessManager\ConsentStore\{microphone,webcam}`: a use
//! in progress has a `LastUsedTimeStart` but a `LastUsedTimeStop` of 0. A
//! background thread reads those keys every 2 seconds while the bar's dot is on
//! (`[bar] privacy_dot`). Active recording sessions on any microphone count
//! as well, since that record isn't always kept up to date.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InUse {
    /// App names using the microphone.
    pub mic: Vec<String>,
    /// App names using the camera.
    pub camera: Vec<String>,
}

impl InUse {
    pub fn any(&self) -> bool {
        !self.mic.is_empty() || !self.camera.is_empty()
    }
}

static STATE: Mutex<Option<InUse>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static CHANGED: AtomicBool = AtomicBool::new(false);
/// Window told about changes (Beckon's main window).
static NOTIFY: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Posted to the main window when what's in use changed.
pub const WM_BECKON_PRIVACY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 71;

/// Marks a change and tells the main window, so the bars repaint now.
fn changed() {
    CHANGED.store(true, Ordering::SeqCst);
    let h = NOTIFY.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(windows::Win32::Foundation::HWND(h as *mut _)),
                WM_BECKON_PRIVACY,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

/// The event that ends the watcher's wait early (0 until the watcher runs).
static WAKE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Makes the watcher look now: a recording started or stopped (told by the
/// audio watcher), or watching was switched off. With this the watcher no
/// longer has to wake every two seconds to ask.
pub fn wake() {
    let h = WAKE.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = windows::Win32::System::Threading::SetEvent(
                windows::Win32::Foundation::HANDLE(h as *mut _),
            );
        }
    }
}

/// Starts or stops watching.
pub fn set_enabled(on: bool) {
    let main = crate::app::main_hwnd();
    if !main.is_invalid() {
        NOTIFY.store(main.0 as isize, Ordering::Relaxed);
    }
    ENABLED.store(on, Ordering::SeqCst);
    if !on {
        wake();
        if let Ok(mut s) = STATE.lock() {
            if s.take().is_some_and(|u| u.any()) {
                changed();
            }
        }
        return;
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("privacy".into())
        .spawn(|| {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            let watch = KeyWatch::new();
            let mut capture_seen = 0u64;
            let mut last_full = std::time::Instant::now();
            let mut first = true;
            while ENABLED.load(Ordering::SeqCst) {
                // Wait for a change instead of reading everything every 2 s:
                // Windows signals the privacy keys, and the audio watcher counts
                // recording-session changes. Without either, read every 2 s
                // as before; and a full read once a minute just in case.
                if !first {
                    // With live audio notifications a recording change ends
                    // the wait itself (`wake`): no need to ask every 2 s.
                    let audio_live = crate::audiowatch::live();
                    let woken = WAKE.load(Ordering::Relaxed) != 0;
                    let ms = if audio_live && woken { 60_000 } else { 2000 };
                    let keys = watch.as_ref().map(|w| w.wait(ms));
                    let capture = crate::audiowatch::capture_gen();
                    let due = match keys {
                        None => true,
                        Some(signalled) => {
                            signalled
                                || !audio_live
                                || capture != capture_seen
                                || last_full.elapsed() >= Duration::from_secs(60)
                        }
                    };
                    if !due {
                        continue;
                    }
                    if watch.is_none() {
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
                first = false;
                capture_seen = crate::audiowatch::capture_gen();
                last_full = std::time::Instant::now();
                let probe = crate::stats::probe("mic/camera scan");
                // Windows' record can stop updating (seen on a real PC), so
                // active recording sessions count too.
                let mut mic = in_use("microphone");
                for app in crate::audio::recording_apps() {
                    if !mic.iter().any(|m| m.eq_ignore_ascii_case(&app)) {
                        mic.push(app);
                    }
                }
                mic.sort();
                let now = InUse {
                    mic,
                    camera: in_use("webcam"),
                };
                if let Ok(mut s) = STATE.lock() {
                    if s.as_ref() != Some(&now) {
                        *s = Some(now);
                        changed();
                    }
                }
                drop(probe);
            }
            RUNNING.store(false, Ordering::SeqCst);
            // Turned back on while we were finishing: keep going.
            if ENABLED.load(Ordering::SeqCst) {
                set_enabled(true);
            }
        });
}

/// What's in use now (empty while off).
pub fn current() -> InUse {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .unwrap_or_default()
}

/// True once after the set of apps changed (the bar repaints).
pub fn take_changed() -> bool {
    CHANGED.swap(false, Ordering::SeqCst)
}

fn in_use(capability: &str) -> Vec<String> {
    let base = format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{capability}"
    );
    let mut out = Vec::new();
    for app in subkeys(&base) {
        if app == "NonPackaged" {
            let np = format!("{base}\\NonPackaged");
            for exe in subkeys(&np) {
                if active(&format!("{np}\\{exe}")) {
                    out.push(exe_name(&exe));
                }
            }
        } else if active(&format!("{base}\\{app}")) {
            out.push(package_name(&app));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Names of the subkeys of `HKCU\{path}`.
pub(crate) fn subkeys(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            KEY_READ,
            &mut key,
        ) != ERROR_SUCCESS
        {
            return out;
        }
        let mut i = 0u32;
        loop {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            if RegEnumKeyExW(
                key,
                i,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            ) != ERROR_SUCCESS
            {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            i += 1;
        }
        let _ = RegCloseKey(key);
    }
    out
}

fn qword(path: &str, name: &str) -> Option<u64> {
    crate::util::reg_qword(
        HKEY_CURRENT_USER,
        &HSTRING::from(path),
        &HSTRING::from(name),
    )
}

fn active(path: &str) -> bool {
    qword(path, "LastUsedTimeStart").is_some_and(|s| s != 0)
        && qword(path, "LastUsedTimeStop") == Some(0)
}

/// "C:#Program Files#App#app.exe" -> "app".
fn exe_name(key: &str) -> String {
    let file = key.rsplit('#').next().unwrap_or(key);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .to_string()
}

/// "Microsoft.WindowsCamera_8wekyb3d8bbwe" -> "WindowsCamera".
fn package_name(key: &str) -> String {
    let name = key.split('_').next().unwrap_or(key);
    name.rsplit('.').next().unwrap_or(name).to_string()
}

/// Change notifications on the microphone and camera consent keys.
struct KeyWatch {
    keys: Vec<HKEY>,
    events: Vec<windows::Win32::Foundation::HANDLE>,
}

impl KeyWatch {
    fn new() -> Option<KeyWatch> {
        use windows::Win32::System::Threading::CreateEventW;
        let mut w = KeyWatch {
            keys: Vec::new(),
            events: Vec::new(),
        };
        for cap in ["microphone", "webcam"] {
            let path = format!(
                "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{cap}"
            );
            let mut key = HKEY::default();
            unsafe {
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(path),
                    None,
                    KEY_NOTIFY,
                    &mut key,
                ) != ERROR_SUCCESS
                {
                    continue;
                }
                let Ok(ev) = CreateEventW(None, false, false, None) else {
                    let _ = RegCloseKey(key);
                    continue;
                };
                w.keys.push(key);
                w.events.push(ev);
            }
        }
        if w.keys.is_empty() {
            return None;
        }
        for i in 0..w.keys.len() {
            if !w.arm(i) {
                return None;
            }
        }
        // Last, without a key: signalled by `wake`.
        if let Ok(ev) =
            unsafe { windows::Win32::System::Threading::CreateEventW(None, false, false, None) }
        {
            WAKE.store(ev.0 as isize, Ordering::Relaxed);
            w.events.push(ev);
        }
        Some(w)
    }

    fn arm(&self, i: usize) -> bool {
        unsafe {
            RegNotifyChangeKeyValue(
                self.keys[i],
                true,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                Some(self.events[i]),
                true,
            ) == ERROR_SUCCESS
        }
    }

    /// Waits up to `ms`; true if a key changed (and re-arms it).
    fn wait(&self, ms: u32) -> bool {
        use windows::Win32::Foundation::{WAIT_EVENT, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::WaitForMultipleObjects;
        let r: WAIT_EVENT = unsafe { WaitForMultipleObjects(&self.events, false, ms) };
        let i = r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
        if i < self.events.len() {
            if i < self.keys.len() {
                self.arm(i);
            }
            true
        } else {
            false
        }
    }
}

impl Drop for KeyWatch {
    fn drop(&mut self) {
        // Before the handles close: `wake` must not signal a closed one.
        WAKE.store(0, Ordering::Relaxed);
        unsafe {
            for k in &self.keys {
                let _ = RegCloseKey(*k);
            }
            for e in &self.events {
                let _ = windows::Win32::Foundation::CloseHandle(*e);
            }
        }
    }
}
