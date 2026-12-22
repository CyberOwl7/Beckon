//! Quick-settings back ends: volume, brightness, media keys, theme, power.

use std::cell::RefCell;
use std::sync::mpsc;

use windows::core::w;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_APP, WM_SETTINGCHANGE,
};

// ---------- Volume ----------

fn endpoint() -> Option<IAudioEndpointVolume> {
    // The main thread keeps the default output open (and follows changes).
    if let Some(ep) = crate::audiowatch::default_endpoint() {
        return Some(ep);
    }
    unsafe {
        let e: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER).ok()?;
        let dev = e.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

/// Master volume 0..=100 of the default output, or None without an output device.
pub fn volume() -> Option<u32> {
    let v = unsafe { endpoint()?.GetMasterVolumeLevelScalar().ok()? };
    Some((v * 100.0).round() as u32)
}

/// Volume and mute with one device lookup.
pub fn volume_and_mute() -> Option<(u32, bool)> {
    let ep = endpoint()?;
    unsafe {
        let v = ep.GetMasterVolumeLevelScalar().ok()?;
        let m = ep.GetMute().is_ok_and(|b| b.as_bool());
        Some(((v * 100.0).round() as u32, m))
    }
}

pub fn set_volume(percent: u32) {
    if let Some(ep) = endpoint() {
        set_volume_on(&ep, percent);
    }
}

/// Sets one device's volume, the default or not. False if it isn't there.
pub fn set_device_volume(id: &str, percent: u32) -> bool {
    let ep = unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
            .and_then(|e| e.GetDevice(&windows::core::HSTRING::from(id)))
            .and_then(|d| d.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None))
    };
    match ep {
        Ok(ep) => {
            set_volume_on(&ep, percent);
            true
        }
        Err(_) => false,
    }
}

fn set_volume_on(ep: &IAudioEndpointVolume, percent: u32) {
    unsafe {
        let _ = ep.SetMasterVolumeLevelScalar(percent.min(100) as f32 / 100.0, std::ptr::null());
        if percent > 0 {
            let _ = ep.SetMute(false, std::ptr::null());
        }
    }
}

pub fn muted() -> bool {
    endpoint()
        .and_then(|ep| unsafe { ep.GetMute().ok() })
        .is_some_and(|b| b.as_bool())
}

pub fn toggle_mute() {
    if let Some(ep) = endpoint() {
        unsafe {
            let m = ep.GetMute().is_ok_and(|b| b.as_bool());
            let _ = ep.SetMute(!m, std::ptr::null());
        }
    }
}

// ---------- Media keys ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    PlayPause,
    Next,
    Previous,
}

pub fn media(key: Media) {
    let vk = match key {
        Media::PlayPause => VK_MEDIA_PLAY_PAUSE,
        Media::Next => VK_MEDIA_NEXT_TRACK,
        Media::Previous => VK_MEDIA_PREV_TRACK,
    };
    let make = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [
        make(KEYEVENTF_EXTENDEDKEY),
        make(KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP),
    ];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Presses Win+`key` (for example 'N' for the notification center), tagged as
/// Beckon's own input.
pub fn win_key(key: u16) {
    let make = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: crate::mouse::BECKON_INPUT_TAG,
            },
        },
    };
    let inputs = [
        make(VK_LWIN, false),
        make(VIRTUAL_KEY(key), false),
        make(VIRTUAL_KEY(key), true),
        make(VK_LWIN, true),
    ];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Opens the Windows notification center with the calendar. The
/// ms-actioncenter: link does nothing while the taskbar is hidden; Win+N works.
pub fn open_notification_center() {
    win_key(b'N' as u16);
}

// ---------- Theme ----------

/// Switches Windows (apps and system) between light and dark.
pub fn toggle_dark_mode() {
    let to_light: u32 = if crate::theme::system_is_dark() { 1 } else { 0 };
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    unsafe {
        for name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_DWORD.0,
                Some(&to_light as *const u32 as *const _),
                4,
            );
        }
    }
    // Each window is told and waited for in turn, which froze the bar for
    // seconds with many windows open: on its own thread. The message carries a
    // pointer, so it can't be sent without waiting (SendNotifyMessage).
    let _ = std::thread::Builder::new()
        .name("theme change".into())
        .spawn(|| unsafe {
            let area = w!("ImmersiveColorSet");
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(area.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                200,
                None,
            );
        });
}

// ---------- Power ----------

/// Whether the last mouse button or key press came from injected (synthetic)
/// input, as test automation and remote-control tools send. The input hooks
/// keep it current.
static LAST_PRESS_INJECTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Called by the mouse and keyboard hooks on every button or key press.
pub fn note_press(injected: bool) {
    LAST_PRESS_INJECTED.store(injected, std::sync::atomic::Ordering::Relaxed);
}

/// The file that turns every power action off while it exists:
/// `%APPDATA%\Beckon\no-power-actions`. Test runs create it first.
pub fn power_lock_file() -> std::path::PathBuf {
    crate::paths::config_dir().join("no-power-actions")
}

/// Lock, sleep, sign out, restart and shut down run only for a real person:
/// never from synthetic input, and never while the lock file exists.
fn power_allowed(what: &str) -> bool {
    if power_lock_file().exists() {
        tracing::warn!("{what} blocked: power actions are locked (no-power-actions file)");
        return false;
    }
    if LAST_PRESS_INJECTED.load(std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!("{what} blocked: the confirming press was synthetic input");
        return false;
    }
    tracing::info!("{what} requested by the user");
    true
}

/// Quit Beckon from its menus: guarded like the power actions, so a test run
/// (or a stray synthetic click) can't quit it.
pub fn quit(main: windows::Win32::Foundation::HWND) {
    if power_allowed("quit") {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(main),
                crate::app::WM_BECKON_QUIT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

pub fn lock() {
    if power_allowed("lock") {
        unsafe {
            let _ = windows::Win32::System::Shutdown::LockWorkStation();
        }
    }
}

pub fn sleep() {
    if power_allowed("sleep") {
        unsafe {
            let _ = windows::Win32::System::Power::SetSuspendState(0, 0, 0);
        }
    }
}

pub fn restart() {
    if power_allowed("restart") {
        run_shutdown(&["/r", "/t", "0"]);
    }
}

pub fn shut_down() {
    if power_allowed("shut down") {
        run_shutdown(&["/s", "/t", "0"]);
    }
}

pub fn sign_out() {
    if power_allowed("sign out") {
        run_shutdown(&["/l"]);
    }
}

fn run_shutdown(args: &[&str]) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if let Err(e) = std::process::Command::new("shutdown.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        tracing::error!("shutdown.exe failed: {e}");
    }
}

// ---------- Brightness (DDC/CI) ----------
//
// DDC/CI talks to the monitor over its cable and each call can take 50-500 ms,
// so all of it runs on a worker thread. The UI keeps the last known values.

pub const WM_BECKON_BRIGHTNESS: u32 = WM_APP + 9;

#[derive(Debug, Clone)]
pub struct Brightness {
    pub monitor: isize,
    /// Percent, or None when the monitor does not support DDC/CI brightness.
    pub percent: Option<u32>,
}

enum Job {
    Query(Vec<isize>),
    Set(isize, u32),
}

struct Worker {
    tx: mpsc::Sender<Job>,
}

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    static KNOWN: RefCell<Vec<Brightness>> = const { RefCell::new(Vec::new()) };
}

static RESULTS: std::sync::Mutex<Vec<Brightness>> = std::sync::Mutex::new(Vec::new());

fn with_physical<R>(monitor: isize, f: impl Fn(HANDLE) -> Option<R>) -> Option<R> {
    unsafe {
        let hmon = HMONITOR(monitor as *mut _);
        let mut n = 0u32;
        GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut n).ok()?;
        if n == 0 {
            return None;
        }
        let mut list = vec![PHYSICAL_MONITOR::default(); n as usize];
        GetPhysicalMonitorsFromHMONITOR(hmon, &mut list).ok()?;
        let r = list.iter().find_map(|pm| f(pm.hPhysicalMonitor));
        let _ = DestroyPhysicalMonitors(&list);
        r
    }
}

fn read(monitor: isize) -> Option<u32> {
    with_physical(monitor, |h| {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        let ok = unsafe { GetMonitorBrightness(h, &mut min, &mut cur, &mut max) } != 0;
        // Some monitors report a level outside their own limits.
        (ok && max > min).then(|| {
            let cur = cur.clamp(min, max);
            ((cur - min) * 100 + (max - min) / 2) / (max - min)
        })
    })
}

fn write(monitor: isize, percent: u32) {
    with_physical(monitor, |h| {
        let (mut min, mut cur, mut max) = (0u32, 0u32, 0u32);
        if unsafe { GetMonitorBrightness(h, &mut min, &mut cur, &mut max) } == 0 || max <= min {
            return None;
        }
        let value = min + (max - min) * percent.min(100) / 100;
        (unsafe { SetMonitorBrightness(h, value) } != 0).then_some(())
    });
}

fn worker(notify: isize) -> Worker {
    let (tx, rx) = mpsc::channel::<Job>();
    let _ = std::thread::Builder::new()
        .name("brightness".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            while let Ok(job) = rx.recv() {
                // Coalesce: while the user drags a slider only the newest value matters.
                let mut jobs = vec![job];
                while let Ok(j) = rx.try_recv() {
                    jobs.push(j);
                }
                let mut latest_set: Vec<(isize, u32)> = Vec::new();
                let mut queries: Vec<isize> = Vec::new();
                for j in jobs {
                    match j {
                        Job::Set(m, p) => {
                            latest_set.retain(|(x, _)| *x != m);
                            latest_set.push((m, p));
                        }
                        Job::Query(ms) => queries = ms,
                    }
                }
                for (m, p) in latest_set {
                    write(m, p);
                }
                if !queries.is_empty() {
                    let results: Vec<Brightness> = queries
                        .into_iter()
                        .map(|m| Brightness {
                            monitor: m,
                            percent: read(m),
                        })
                        .collect();
                    *RESULTS.lock().unwrap_or_else(|e| e.into_inner()) = results;
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(notify as *mut _)),
                            WM_BECKON_BRIGHTNESS,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        });
    Worker { tx }
}

fn send(notify: HWND, job: Job) {
    WORKER.with(|w| {
        let mut w = w.borrow_mut();
        if w.is_none() {
            *w = Some(worker(notify.0 as isize));
        }
        if let Some(w) = w.as_ref() {
            let _ = w.tx.send(job);
        }
    });
}

/// Asks the monitors for their brightness; `notify` gets WM_BECKON_BRIGHTNESS when known.
pub fn query_brightness(notify: HWND) {
    let mons: Vec<isize> = crate::monitors::all()
        .iter()
        .map(|m| m.handle.0 as isize)
        .collect();
    send(notify, Job::Query(mons));
}

pub fn set_brightness(notify: HWND, monitor: isize, percent: u32) {
    KNOWN.with(|k| {
        if let Some(b) = k.borrow_mut().iter_mut().find(|b| b.monitor == monitor) {
            b.percent = Some(percent);
        }
    });
    send(notify, Job::Set(monitor, percent));
}

/// Moves finished query results into the UI thread's cache.
pub fn take_brightness() {
    let results = std::mem::take(&mut *RESULTS.lock().unwrap_or_else(|e| e.into_inner()));
    if !results.is_empty() {
        tracing::info!(?results, "brightness read");
        KNOWN.with(|k| *k.borrow_mut() = results);
    }
}

pub fn brightness() -> Vec<Brightness> {
    KNOWN.with(|k| k.borrow().clone())
}
