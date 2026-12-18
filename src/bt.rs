//! Battery levels of Bluetooth devices (headphones, mice, keyboards), as
//! Windows reports them in the device property `DEVPKEY_Bluetooth_Battery`.
//! Read on a background thread every minute while `[mixer] bluetooth_battery`
//! is on; shown on the mixer's device rows and as a "Devices" line in the
//! cursor menu's quick settings.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use windows::core::GUID;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::DEVPROPKEY;

const BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
    pid: 2,
};
/// DN_STARTED in DEVPKEY_Device_DevNodeStatus: the device is connected and working.
const DN_STARTED: u32 = 0x8;

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub percent: u8,
}

static LIST: Mutex<Vec<Device>> = Mutex::new(Vec::new());
static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Set to read again now (the mixer or quick settings opened); paired with
/// a condvar so the thread sleeps between reads instead of ticking.
static WAKE: (Mutex<bool>, std::sync::Condvar) = (Mutex::new(false), std::sync::Condvar::new());

/// Between reads while nothing shows the batteries.
const IDLE_READ: Duration = Duration::from_secs(300);
/// Reads at most this often, even when asked.
const MIN_GAP: Duration = Duration::from_secs(20);

/// The mixer or quick settings opened: read the batteries again soon.
pub fn refresh_soon() {
    if let Ok(mut w) = WAKE.0.lock() {
        *w = true;
        WAKE.1.notify_all();
    }
}

fn sleep_until_wanted() {
    let Ok(mut w) = WAKE.0.lock() else {
        std::thread::sleep(IDLE_READ);
        return;
    };
    let start = std::time::Instant::now();
    while !*w && ENABLED.load(Ordering::SeqCst) {
        let left = IDLE_READ.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        match WAKE.1.wait_timeout(w, left) {
            Ok((g, _)) => w = g,
            Err(_) => return,
        }
    }
    *w = false;
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    if !on {
        refresh_soon();
        if let Ok(mut l) = LIST.lock() {
            l.clear();
        }
        return;
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("bt-battery".into())
        .spawn(|| {
            while ENABLED.load(Ordering::SeqCst) {
                let found = {
                    let _probe = crate::stats::probe("bluetooth battery scan");
                    read()
                };
                if let Ok(mut l) = LIST.lock() {
                    // Turned off while reading: leave the list empty.
                    if ENABLED.load(Ordering::SeqCst) {
                        *l = found;
                    }
                }
                let read_at = std::time::Instant::now();
                sleep_until_wanted();
                // Asked again right after a read: wait out the minimum gap.
                let since = read_at.elapsed();
                if since < MIN_GAP && ENABLED.load(Ordering::SeqCst) {
                    std::thread::sleep(MIN_GAP - since);
                }
            }
            RUNNING.store(false, Ordering::SeqCst);
            // Turned back on while we were finishing: keep going.
            if ENABLED.load(Ordering::SeqCst) {
                set_enabled(true);
            }
        });
}

/// Connected devices that report a battery level.
pub fn devices() -> Vec<Device> {
    LIST.lock().map(|l| l.clone()).unwrap_or_default()
}

/// The battery of the Bluetooth device behind an audio device called `name`
/// ("Headphones (WH-1000XM4)" matches "WH-1000XM4").
pub fn battery_for(name: &str) -> Option<u8> {
    let lower = name.to_lowercase();
    devices()
        .into_iter()
        .filter(|d| d.name.len() >= 3 && lower.contains(&d.name.to_lowercase()))
        .max_by_key(|d| d.name.len())
        .map(|d| d.percent)
}

/// "WH-1000XM4 80%   MX Master 55%"
pub fn summary() -> Option<String> {
    let list = devices();
    (!list.is_empty()).then(|| {
        list.iter()
            .map(|d| format!("{} {}%", d.name, d.percent))
            .collect::<Vec<_>>()
            .join("   ")
    })
}

fn read() -> Vec<Device> {
    let mut out: Vec<Device> = Vec::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(None, None, None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
        else {
            return out;
        };
        let mut i = 0u32;
        loop {
            let mut data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(set, i, &mut data).is_err() {
                break;
            }
            i += 1;
            let mut ty = DEVPROPTYPE::default();
            let mut level = [0u8; 1];
            if SetupDiGetDevicePropertyW(set, &data, &BATTERY, &mut ty, Some(&mut level), None, 0)
                .is_err()
                || level[0] > 100
            {
                continue;
            }
            let mut status = [0u8; 4];
            let started = SetupDiGetDevicePropertyW(
                set,
                &data,
                &DEVPKEY_Device_DevNodeStatus,
                &mut ty,
                Some(&mut status),
                None,
                0,
            )
            .is_ok()
                && u32::from_le_bytes(status) & DN_STARTED != 0;
            if !started {
                continue;
            }
            let mut name = [0u8; 512];
            let mut size = 0u32;
            let got = SetupDiGetDevicePropertyW(
                set,
                &data,
                &DEVPKEY_Device_FriendlyName,
                &mut ty,
                Some(&mut name),
                Some(&mut size),
                0,
            )
            .is_ok();
            if !got {
                continue;
            }
            let units: Vec<u16> = name[..(size as usize).min(name.len())]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|c| *c != 0)
                .collect();
            let name = clean(&String::from_utf16_lossy(&units));
            if name.is_empty() {
                continue;
            }
            // One physical device shows up as several nodes: keep one per name.
            match out.iter_mut().find(|d| d.name == name) {
                Some(d) => d.percent = d.percent.min(level[0]),
                None => out.push(Device {
                    name,
                    percent: level[0],
                }),
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Drops Windows' suffixes: "WH-1000XM4 Hands-Free AG" -> "WH-1000XM4".
fn clean(name: &str) -> String {
    let mut n = name.trim().to_string();
    for suffix in [
        " Hands-Free AG",
        " Hands-Free",
        " Avrcp Transport",
        " Stereo",
        " LE",
    ] {
        if let Some(s) = n.strip_suffix(suffix) {
            n = s.trim().to_string();
        }
    }
    n
}
