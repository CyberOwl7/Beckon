//! Battery levels of Bluetooth devices (headphones, mice, keyboards), as
//! Windows reports them in the device property `DEVPKEY_Bluetooth_Battery`.
//! Read on a background thread every few minutes while `[mixer] bluetooth_battery`
//! is on; shown on the mixer's device rows and as a "Devices" line in the
//! cursor menu's quick settings.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use windows::core::GUID;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::{DEVPROPKEY, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
    pid: 2,
};
/// Whether a Bluetooth device is connected (undocumented; a boolean on the
/// nodes of the device itself, not on those of its services).
const CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x83DA6326_97A6_4088_9453_A1923F573B29),
    pid: 15,
};
/// DN_STARTED in DEVPKEY_Device_DevNodeStatus: the device works. Paired
/// headphones keep it, and their last battery level, while they are away.
const DN_STARTED: u32 = 0x8;
/// The container of everything that is part of the PC itself.
const THIS_PC: GUID = GUID::from_u128(0x00000000_0000_0000_FFFF_FFFFFFFFFFFF);

/// Tells the main window that the list changed.
pub const WM_BECKON_BATTERIES: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 76;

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

/// `main` gets WM_BECKON_BATTERIES when the list changes.
pub fn set_enabled(on: bool, main: isize) {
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
        .spawn(move || {
            while ENABLED.load(Ordering::SeqCst) {
                let found = {
                    let _probe = crate::stats::probe("bluetooth battery scan");
                    read()
                };
                let changed = LIST.lock().is_ok_and(|mut l| {
                    // Turned off while reading: leave the list empty.
                    let new = ENABLED.load(Ordering::SeqCst) && *l != found;
                    if new {
                        *l = found;
                    }
                    new
                });
                if changed {
                    unsafe {
                        let _ = PostMessageW(
                            Some(crate::util::isize_to_hwnd(main)),
                            WM_BECKON_BATTERIES,
                            WPARAM(0),
                            LPARAM(0),
                        );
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
                set_enabled(true, main);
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

/// A device property of up to `N` bytes: its type, the bytes and their number.
unsafe fn property<const N: usize>(
    set: HDEVINFO,
    data: &SP_DEVINFO_DATA,
    key: &DEVPROPKEY,
) -> Option<(DEVPROPTYPE, [u8; N], usize)> {
    let mut ty = DEVPROPTYPE::default();
    let mut buf = [0u8; N];
    let mut size = 0u32;
    SetupDiGetDevicePropertyW(set, data, key, &mut ty, Some(&mut buf), Some(&mut size), 0).ok()?;
    Some((ty, buf, (size as usize).min(N)))
}

/// The physical device a node belongs to; None for parts of the PC itself.
unsafe fn container(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<GUID> {
    let (_, b, 16) = property::<16>(set, data, &DEVPKEY_Device_ContainerId)? else {
        return None;
    };
    let id = GUID {
        data1: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        data2: u16::from_le_bytes([b[4], b[5]]),
        data3: u16::from_le_bytes([b[6], b[7]]),
        data4: [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
    };
    (id != THIS_PC && id != GUID::zeroed()).then_some(id)
}

/// The level and name of a node that reports a battery.
unsafe fn battery(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<Device> {
    let (_, [percent], _) = property::<1>(set, data, &BATTERY)?;
    if percent > 100 {
        return None;
    }
    let (_, status, _) = property::<4>(set, data, &DEVPKEY_Device_DevNodeStatus)?;
    if u32::from_le_bytes(status) & DN_STARTED == 0 {
        return None;
    }
    let (_, name, size) = property::<512>(set, data, &DEVPKEY_Device_FriendlyName)?;
    let units: Vec<u16> = name[..size]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|c| *c != 0)
        .collect();
    let name = clean(&String::from_utf16_lossy(&units));
    (!name.is_empty()).then_some(Device { name, percent })
}

/// A node with a battery, or one that says whether its device is connected.
#[derive(Default)]
struct Node {
    container: Option<GUID>,
    connected: Option<bool>,
    battery: Option<Device>,
}

fn read() -> Vec<Device> {
    let mut nodes: Vec<Node> = Vec::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(None, None, None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
        else {
            return Vec::new();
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
            let connected = property::<1>(set, &data, &CONNECTED)
                .filter(|(ty, ..)| *ty == DEVPROP_TYPE_BOOLEAN)
                .map(|(_, [b], _)| b != 0);
            let battery = battery(set, &data);
            if connected.is_some() || battery.is_some() {
                nodes.push(Node {
                    container: container(set, &data),
                    connected,
                    battery,
                });
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    connected_batteries(&nodes)
}

/// The batteries of devices that are connected. A device shows up as several
/// nodes (one for each service, and for each kind of Bluetooth): it is away
/// when some say so and none says it is connected.
fn connected_batteries(nodes: &[Node]) -> Vec<Device> {
    let mut out: Vec<Device> = Vec::new();
    for node in nodes {
        let Some(b) = &node.battery else { continue };
        let said = nodes
            .iter()
            .filter(|n| n.container.is_some() && n.container == node.container)
            .filter_map(|n| n.connected)
            .chain(node.connected)
            .max();
        if said == Some(false) {
            continue;
        }
        // One physical device shows up as several nodes: keep one per name.
        match out.iter_mut().find(|d| d.name == b.name) {
            Some(d) => d.percent = d.percent.min(b.percent),
            None => out.push(b.clone()),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_connected_devices_show_their_battery() {
        let node = |id: u128, connected, battery: Option<(&str, u8)>| Node {
            container: (id != 0).then(|| GUID::from_u128(id)),
            connected,
            battery: battery.map(|(name, percent)| Device {
                name: name.into(),
                percent,
            }),
        };
        let nodes = [
            // Away: the service keeps the last level, the device says no.
            node(1, None, Some(("Buds", 70))),
            node(1, Some(false), None),
            // Connected one way (of two).
            node(2, Some(false), Some(("Headset", 60))),
            node(2, Some(true), None),
            node(2, None, Some(("Headset", 50))),
            // Nothing says so either way, also not the devices without an ID.
            node(3, None, Some(("Mouse", 40))),
            node(0, None, Some(("Pen", 30))),
            node(0, Some(false), Some(("Old pen", 20))),
        ];
        let found: Vec<_> = connected_batteries(&nodes)
            .into_iter()
            .map(|d| (d.name, d.percent))
            .collect();
        let expected = [("Headset", 50), ("Mouse", 40), ("Pen", 30)];
        assert_eq!(found, expected.map(|(n, p)| (n.to_string(), p)));
    }
}
