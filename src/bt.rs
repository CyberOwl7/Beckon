//! Battery levels of connected Bluetooth devices (headphones, mice, keyboards,
//! controllers), shown on the bar, in the cursor menu and in the mixer.
//!
//! Windows reports them in the device property `DEVPKEY_Bluetooth_Battery`.
//! Low Energy devices are also asked themselves. A background thread does both
//! when a device connects or disconnects, when something that shows the levels
//! opens, and every few minutes, while `[mixer] bluetooth_battery` is on.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{GUID, HSTRING};
use windows::Devices::Bluetooth::GenericAttributeProfile::*;
use windows::Devices::Bluetooth::{
    BluetoothCacheMode, BluetoothConnectionStatus as Status, BluetoothDevice, BluetoothLEDevice,
};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::DataReader;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::DEVPROPKEY;

use crate::battery::{Battery, Kind};

/// The standard Bluetooth battery service and the level in it.
const BATTERY_SERVICE: GUID = GUID::from_u128(0x0000180F_0000_1000_8000_00805F9B34FB);
const BATTERY_LEVEL: GUID = GUID::from_u128(0x00002A19_0000_1000_8000_00805F9B34FB);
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

static LIST: Mutex<Vec<Battery>> = Mutex::new(Vec::new());
/// How many devices are connected, with or without a battery level.
static CONNECTED_NOW: AtomicUsize = AtomicUsize::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Why the thread should read again before its time.
#[derive(Default)]
struct Wake {
    /// Something that shows the batteries opened.
    asked: bool,
    /// A device connected or disconnected, or reading was switched off.
    changed: bool,
}

/// Paired with a condvar so the thread sleeps between reads instead of ticking.
static WAKE: (Mutex<Wake>, std::sync::Condvar) = (
    Mutex::new(Wake {
        asked: false,
        changed: false,
    }),
    std::sync::Condvar::new(),
);

/// The Bluetooth Low Energy devices that are connected, by Windows' ID.
static CONNECTED_LE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Between reads while nothing happens.
const IDLE_READ: Duration = Duration::from_secs(300);
/// Reads at most this often because something asks.
const MIN_GAP: Duration = Duration::from_secs(20);
/// Reads after a device connected or disconnected: Windows takes a moment to
/// note it, and headphones tell their level some seconds after they connect.
const AFTER_CHANGE: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(4),
    Duration::from_secs(15),
    Duration::from_secs(40),
];

fn wake(set: impl Fn(&mut Wake)) {
    if let Ok(mut w) = WAKE.0.lock() {
        set(&mut w);
        WAKE.1.notify_all();
    }
}

/// The mixer or the cursor menu opened: read the batteries again soon.
pub fn refresh_soon() {
    wake(|w| w.asked = true);
}

/// How long after the last read the next one is due. `follow_up` is the
/// nearest read that a change asked for, counted from the last read too.
fn due(asked: bool, follow_up: Option<Duration>) -> Duration {
    let regular = if asked { MIN_GAP } else { IDLE_READ };
    follow_up.map_or(regular, |f| f.min(regular))
}

/// Sleeps until it is time for the next read. `follow_ups` are the reads still
/// to come after the last change.
fn sleep_until_wanted(read_at: Instant, follow_ups: &mut Vec<Instant>) {
    let Ok(mut w) = WAKE.0.lock() else {
        std::thread::sleep(IDLE_READ);
        return;
    };
    while ENABLED.load(Ordering::SeqCst) {
        if std::mem::take(&mut w.changed) {
            let now = Instant::now();
            *follow_ups = AFTER_CHANGE.iter().map(|d| now + *d).collect();
        }
        let next = follow_ups
            .first()
            .map(|t| t.saturating_duration_since(read_at));
        let left = due(w.asked, next).saturating_sub(read_at.elapsed());
        if left.is_zero() {
            break;
        }
        match WAKE.1.wait_timeout(w, left) {
            Ok((g, _)) => w = g,
            Err(_) => return,
        }
    }
    w.asked = false;
    let now = Instant::now();
    follow_ups.retain(|t| *t > now);
}

/// Shows `found`; `main` gets WM_BECKON_BATTERIES if it is news.
fn publish(found: Vec<Battery>, main: isize) {
    let changed = LIST.lock().is_ok_and(|mut l| {
        // Turned off while reading: leave the list empty.
        let new = ENABLED.load(Ordering::SeqCst) && *l != found;
        if new {
            *l = found;
        }
        new
    });
    if changed {
        tell(main);
    }
}

/// Notes how many devices are connected.
fn count(n: usize, main: isize) {
    if CONNECTED_NOW.swap(n, Ordering::SeqCst) != n {
        tell(main);
    }
}

fn tell(main: isize) {
    crate::util::post(crate::util::isize_to_hwnd(main), WM_BECKON_BATTERIES, 0, 0);
}

/// `main` gets WM_BECKON_BATTERIES when the list changes.
pub fn set_enabled(on: bool, main: isize) {
    ENABLED.store(on, Ordering::SeqCst);
    if !on {
        wake(|w| w.changed = true);
        if LIST
            .lock()
            .is_ok_and(|mut l| !std::mem::take(&mut *l).is_empty())
        {
            tell(main);
        }
        return;
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = crate::util::spawn_com("bt-battery", move || {
        let watchers = [
            BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(Status::Connected)
                .and_then(|s| watch(&s, true)),
            BluetoothDevice::GetDeviceSelectorFromConnectionStatus(Status::Connected)
                .and_then(|s| watch(&s, false)),
        ];
        for e in watchers.iter().filter_map(|w| w.as_ref().err()) {
            tracing::warn!("not told when Bluetooth devices connect: {e}");
        }
        let mut follow_ups = Vec::new();
        // What the connected devices said themselves.
        let mut told = Vec::new();
        let mut silent = BTreeSet::new();
        while ENABLED.load(Ordering::SeqCst) {
            let read_at = Instant::now();
            if let Some(mut list) = crate::battery::simulated() {
                list.retain(|b| b.kind != Kind::ThisPc);
                count(list.len(), main);
                publish(list, main);
            } else {
                let nodes = {
                    let _probe = crate::stats::probe("bluetooth battery scan");
                    read()
                };
                let connected = CONNECTED_LE.lock().map(|c| c.clone()).unwrap_or_default();
                told.retain(|t: &Told| connected.contains(&t.id));
                count(connected_devices(&nodes), main);
                publish(connected_batteries(&nodes, &told), main);
                // Asking takes a moment, over the air.
                if !connected.is_empty() {
                    for id in &connected {
                        match ask(id) {
                            Ok(Some(t)) => {
                                told.retain(|old| old.id != t.id);
                                told.push(t);
                            }
                            Ok(None) => {}
                            // Said once for each device.
                            Err(e) => {
                                if silent.insert(id.clone()) {
                                    tracing::info!(
                                        "a Bluetooth device didn't tell its battery level: {e}"
                                    );
                                }
                            }
                        }
                    }
                    let still = CONNECTED_LE.lock().map(|c| c.clone()).unwrap_or_default();
                    told.retain(|t| still.contains(&t.id));
                    publish(connected_batteries(&nodes, &told), main);
                }
            }
            sleep_until_wanted(read_at, &mut follow_ups);
        }
        for w in watchers.iter().flatten() {
            let _ = w.Stop();
        }
        if let Ok(mut c) = CONNECTED_LE.lock() {
            c.clear();
        }
        RUNNING.store(false, Ordering::SeqCst);
        // Turned back on while we were finishing: keep going.
        if ENABLED.load(Ordering::SeqCst) {
            set_enabled(true, main);
        }
    });
}

/// Watches the devices `selector` finds: the connected ones, so one that
/// connects is added and one that disconnects removed.
fn watch(selector: &HSTRING, le: bool) -> windows::core::Result<DeviceWatcher> {
    let w = DeviceInformation::CreateWatcherAqsFilter(selector)?;
    w.Added(&TypedEventHandler::new(
        move |_, info: windows::core::Ref<DeviceInformation>| {
            if let (true, Some(info)) = (le, info.as_ref()) {
                let id = info.Id()?.to_string_lossy();
                if let Ok(mut c) = CONNECTED_LE.lock() {
                    c.insert(id);
                }
            }
            wake(|w| w.changed = true);
            Ok(())
        },
    ))?;
    w.Removed(&TypedEventHandler::new(
        move |_, info: windows::core::Ref<DeviceInformationUpdate>| {
            if let (true, Some(info)) = (le, info.as_ref()) {
                let id = info.Id()?.to_string_lossy();
                if let Ok(mut c) = CONNECTED_LE.lock() {
                    c.remove(&id);
                }
            }
            wake(|w| w.changed = true);
            Ok(())
        },
    ))?;
    // Without a handler for this one the others stop after the first round.
    w.Updated(&TypedEventHandler::new(|_, _| Ok(())))?;
    w.Start()?;
    Ok(w)
}

/// What a connected Low Energy device said about itself.
struct Told {
    id: String,
    address: u64,
    name: String,
    kind: Kind,
    percent: u8,
}

/// Asks a connected Low Energy device for its battery level. Windows only
/// reads it now and then, so the level it knows can be hours old. None if it
/// has none to tell, or isn't connected after all.
fn ask(id: &str) -> windows::core::Result<Option<Told>> {
    let device = BluetoothLEDevice::FromIdAsync(&HSTRING::from(id))?.join()?;
    let told = told_by(id, &device);
    // Left open, it would keep the device connected.
    let _ = device.Close();
    told
}

fn told_by(id: &str, device: &BluetoothLEDevice) -> windows::core::Result<Option<Told>> {
    // Never the one to connect a device: asking would.
    if device.ConnectionStatus()? != Status::Connected {
        return Ok(None);
    }
    let Some(percent) = level(device)? else {
        return Ok(None);
    };
    let look = device.Appearance().and_then(|a| a.RawValue());
    Ok(Some(Told {
        id: id.into(),
        address: device.BluetoothAddress()?,
        name: clean(&device.Name()?.to_string_lossy()),
        kind: look.map(kind_of_appearance).unwrap_or_default(),
        percent,
    }))
}

fn level(device: &BluetoothLEDevice) -> windows::core::Result<Option<u8>> {
    let services = device
        .GetGattServicesForUuidWithCacheModeAsync(BATTERY_SERVICE, BluetoothCacheMode::Cached)?
        .join()?
        .Services()?;
    let mut found = Ok(None);
    for i in 0..services.Size()? {
        let service = services.GetAt(i)?;
        if !matches!(found, Ok(Some(_))) {
            found = level_in(&service);
        }
        let _ = service.Close();
    }
    found
}

fn level_in(service: &GattDeviceService) -> windows::core::Result<Option<u8>> {
    let found = service
        .GetCharacteristicsForUuidWithCacheModeAsync(BATTERY_LEVEL, BluetoothCacheMode::Cached)?
        .join()?
        .Characteristics()?;
    if found.Size()? == 0 {
        return Ok(None);
    }
    let read = found
        .GetAt(0)?
        .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)?
        .join()?;
    if read.Status()? != GattCommunicationStatus::Success {
        return Ok(None);
    }
    let value = read.Value()?;
    if value.Length()? == 0 {
        return Ok(None);
    }
    let percent = DataReader::FromBuffer(&value)?.ReadByte()?;
    Ok((percent <= 100).then_some(percent))
}

/// What a Low Energy device says it is: the category in the upper ten bits,
/// and for keyboards, mice and the like which of them in the lower six.
fn kind_of_appearance(look: u16) -> Kind {
    match (look >> 6, look & 0x3F) {
        (0x0F, 1) => Kind::Keyboard,
        (0x0F, 2) => Kind::Mouse,
        (0x0F, 3 | 4) => Kind::Controller,
        // Audio sinks and wearable audio devices.
        (0x21 | 0x25, _) => Kind::Headphones,
        _ => Kind::Other,
    }
}

/// How many devices are connected, if that is being followed.
pub fn connected() -> Option<usize> {
    ENABLED
        .load(Ordering::SeqCst)
        .then(|| CONNECTED_NOW.load(Ordering::SeqCst))
}

/// Connected devices that report a battery level.
pub fn devices() -> Vec<Battery> {
    LIST.lock().map(|l| l.clone()).unwrap_or_default()
}

/// The battery of the Bluetooth device behind an audio device called `name`
/// ("Headphones (WH-1000XM4)" matches "WH-1000XM4").
pub fn battery_for(name: &str) -> Option<u8> {
    let lower = name.to_lowercase();
    LIST.lock()
        .ok()?
        .iter()
        .filter(|d| d.name.len() >= 3 && lower.contains(&d.name.to_lowercase()))
        .max_by_key(|d| d.name.len())
        .map(|d| d.percent)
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
    let id = crate::util::guid_from(&b);
    (id != THIS_PC && id != GUID::zeroed()).then_some(id)
}

/// The level and name of a node that reports a battery.
unsafe fn battery(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<(String, u8)> {
    let (_, [percent], _) = property::<1>(set, data, &BATTERY)?;
    if percent > 100 {
        return None;
    }
    let (_, status, _) = property::<4>(set, data, &DEVPKEY_Device_DevNodeStatus)?;
    if u32::from_le_bytes(status) & DN_STARTED == 0 {
        return None;
    }
    let (_, name, size) = property::<512>(set, data, &DEVPKEY_Device_FriendlyName)?;
    let name = clean(&crate::util::from_wide_bytes(&name[..size]));
    (!name.is_empty()).then_some((name, percent))
}

/// The Bluetooth address in a device's instance ID
/// ("BTHLE\\DEV_AABBCCDDEEFF\\7&…").
fn address_in(id: &str) -> Option<u64> {
    let id = id.to_ascii_uppercase();
    let hex = id.split_once("\\DEV_")?.1.get(..12)?;
    u64::from_str_radix(hex, 16).ok()
}

unsafe fn address(set: HDEVINFO, data: &SP_DEVINFO_DATA) -> Option<u64> {
    let mut id = [0u16; 256];
    SetupDiGetDeviceInstanceIdW(set, data, Some(&mut id), None).ok()?;
    address_in(&crate::util::from_wide(&id))
}

/// What a node of this class is a part of.
fn kind_of_class(class: &GUID) -> Kind {
    /// Sound inputs and outputs, and Xbox controllers of both generations.
    const AUDIO_ENDPOINT: GUID = GUID::from_u128(0xC166523C_FE0C_4A94_A586_F1A80CFBBF3E);
    const XBOX: GUID = GUID::from_u128(0x05F5CFE2_4733_4950_A6BB_07AAD01A3A84);
    const XBOX_360: GUID = GUID::from_u128(0xD61CA365_5AF4_4486_998B_9DB734C6CA3E);
    match *class {
        GUID_DEVCLASS_MOUSE => Kind::Mouse,
        GUID_DEVCLASS_KEYBOARD => Kind::Keyboard,
        GUID_DEVCLASS_MEDIA | AUDIO_ENDPOINT => Kind::Headphones,
        XBOX | XBOX_360 => Kind::Controller,
        _ => Kind::Other,
    }
}

/// What a device is, from its name and the kinds of its nodes. Many mice can
/// also press keys and many keyboards move the pointer: without a word in the
/// name that settles it, those are neither.
fn kind_of(name: &str, nodes: &[Kind]) -> Kind {
    let name = name.to_lowercase();
    let named = |words: &[&str]| words.iter().any(|w| name.contains(w));
    let has = |k| nodes.contains(&k);
    if named(&["controller", "gamepad", "joy-con"]) || has(Kind::Controller) {
        Kind::Controller
    } else if has(Kind::Headphones) || named(&["headphone", "headset", "earbud", "buds"]) {
        Kind::Headphones
    } else if named(&["keyboard"]) {
        Kind::Keyboard
    } else if named(&["mouse", "trackball"]) {
        Kind::Mouse
    } else {
        match (has(Kind::Mouse), has(Kind::Keyboard)) {
            (true, false) => Kind::Mouse,
            (false, true) => Kind::Keyboard,
            _ => Kind::Other,
        }
    }
}

/// A node with a battery, one that says whether its device is connected, or
/// one that shows what kind of device it is.
#[derive(Default)]
struct Node {
    container: Option<GUID>,
    address: Option<u64>,
    connected: Option<bool>,
    kind: Kind,
    battery: Option<(String, u8)>,
}

fn read() -> Vec<Node> {
    let mut nodes: Vec<Node> = Vec::new();
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(None, None, None, DIGCF_PRESENT | DIGCF_ALLCLASSES)
        else {
            return nodes;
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
            let kind = kind_of_class(&data.ClassGuid);
            if connected.is_some() || battery.is_some() || kind != Kind::Other {
                nodes.push(Node {
                    container: container(set, &data),
                    address: connected.and_then(|_| address(set, &data)),
                    connected,
                    kind,
                    battery,
                });
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    nodes
}

/// How many devices say that they are connected, each counted once.
fn connected_devices(nodes: &[Node]) -> usize {
    let on = nodes.iter().filter(|n| n.connected == Some(true));
    let all: BTreeSet<_> = on
        .filter_map(|n| n.container)
        .filter(|c| *c != THIS_PC)
        .map(|c| c.to_u128())
        .collect();
    all.len()
}

/// The batteries of devices that are connected. A device shows up as several
/// nodes (one for each service, and for each kind of Bluetooth): it is away
/// when some say so and none says it is connected. What a device `told` itself
/// counts more than what Windows remembers.
fn connected_batteries(nodes: &[Node], told: &[Told]) -> Vec<Battery> {
    let same = |a: &Node, b: &Node| a.container.is_some() && a.container == b.container;
    // Each level with its name, what kind of device has it, and how much it
    // can be trusted.
    let mut found: Vec<(String, u8, Kind, u8)> = Vec::new();
    for node in nodes {
        let Some((name, percent)) = &node.battery else {
            continue;
        };
        let device = || nodes.iter().filter(|n| same(n, node));
        let said = device().filter_map(|n| n.connected).chain(node.connected);
        if said.max() == Some(false) {
            continue;
        }
        let kinds: Vec<Kind> = device().map(|n| n.kind).collect();
        // Connected in another way than this one: an old level.
        let trust = u8::from(node.connected != Some(false));
        found.push((name.clone(), *percent, kind_of(name, &kinds), trust));
    }
    for t in told {
        let own = nodes.iter().find(|n| n.address == Some(t.address));
        let device: Vec<&Node> = own
            .into_iter()
            .flat_map(|own| nodes.iter().filter(move |n| same(n, own)))
            .collect();
        // Under the name the rest of the device has.
        let name = device
            .iter()
            .find_map(|n| n.battery.as_ref().map(|(name, _)| name))
            .unwrap_or(&t.name);
        if name.is_empty() {
            continue;
        }
        let kinds: Vec<Kind> = device.iter().map(|n| n.kind).collect();
        let kind = match t.kind {
            Kind::Other => kind_of(name, &kinds),
            k => k,
        };
        found.push((name.clone(), t.percent, kind, 2));
    }
    // One of each name: the level to trust most, and the lowest of those.
    found.sort_by(|a, b| (&a.0, b.3, a.1).cmp(&(&b.0, a.3, b.1)));
    let mut out: Vec<Battery> = Vec::new();
    for (name, percent, kind, _) in found {
        match out.last_mut().filter(|b| b.name == name) {
            Some(b) if b.kind == Kind::Other => b.kind = kind,
            Some(_) => {}
            None => out.push(Battery {
                kind,
                name,
                percent,
                charging: false,
                minutes_left: None,
            }),
        }
    }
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

    fn node(id: u128, connected: Option<bool>, battery: Option<(&str, u8)>) -> Node {
        Node {
            container: (id != 0).then(|| GUID::from_u128(id)),
            address: connected.map(|_| id as u64),
            connected,
            battery: battery.map(|(name, percent)| (name.into(), percent)),
            ..Default::default()
        }
    }

    fn told(address: u64, name: &str, percent: u8) -> Told {
        Told {
            id: name.into(),
            address,
            name: name.into(),
            kind: Kind::Other,
            percent,
        }
    }

    fn levels(nodes: &[Node], told: &[Told]) -> Vec<(String, u8)> {
        connected_batteries(nodes, told)
            .into_iter()
            .map(|d| (d.name, d.percent))
            .collect()
    }

    fn named(list: &[(&str, u8)]) -> Vec<(String, u8)> {
        list.iter().map(|(n, p)| (n.to_string(), *p)).collect()
    }

    #[test]
    fn only_connected_devices_show_their_battery() {
        let nodes = [
            // Away: the service keeps the last level, the device says no.
            node(1, None, Some(("Buds", 70))),
            node(1, Some(false), None),
            // Connected one way (of two): the other way's level is old.
            node(2, Some(false), Some(("Headset", 20))),
            node(2, Some(true), None),
            node(2, None, Some(("Headset", 50))),
            // Nothing says so either way, also not the devices without an ID.
            node(3, None, Some(("Mouse", 40))),
            node(0, None, Some(("Pen", 30))),
            node(0, Some(false), Some(("Old pen", 20))),
            // Only the way that isn't connected has a level: better than none.
            node(4, Some(false), Some(("Speaker", 60))),
            node(4, Some(true), None),
        ];
        let expected = [("Headset", 50), ("Mouse", 40), ("Pen", 30), ("Speaker", 60)];
        assert_eq!(levels(&nodes, &[]), named(&expected));
    }

    #[test]
    fn what_a_device_says_itself_counts_most() {
        let nodes = [
            node(1, Some(true), Some(("Mouse", 40))),
            // Windows has no level for this one.
            node(2, Some(true), None),
        ];
        let told = [told(1, "MX", 90), told(2, "Keys", 35), told(9, "New", 5)];
        // The first keeps the name that Windows shows.
        let expected = [("Keys", 35), ("Mouse", 90), ("New", 5)];
        assert_eq!(levels(&nodes, &told), named(&expected));
    }

    #[test]
    fn connected_devices_count_once() {
        let nodes = [
            node(1, Some(true), None),
            node(1, Some(true), Some(("Headphones", 60))),
            node(2, Some(false), None),
            node(3, Some(true), None),
            node(4, None, Some(("Old", 10))),
        ];
        assert_eq!(connected_devices(&nodes), 2);
    }

    #[test]
    fn kinds_of_devices() {
        use Kind::*;
        assert_eq!(
            kind_of("SOUNDPEATS Air6 Pro", &[Other, Headphones]),
            Headphones
        );
        assert_eq!(kind_of("MX Master 3", &[Mouse]), Mouse);
        assert_eq!(kind_of("MX Master 3", &[Mouse, Keyboard]), Other);
        assert_eq!(kind_of("Some Mouse", &[Mouse, Keyboard]), Mouse);
        assert_eq!(kind_of("Xbox Wireless Controller", &[]), Controller);
        assert_eq!(kind_of_appearance(0x03C2), Mouse);
        assert_eq!(kind_of_appearance(0x03C1), Keyboard);
        assert_eq!(kind_of_appearance(0x0941), Headphones);
        assert_eq!(kind_of_appearance(0), Other);
    }

    #[test]
    fn addresses_in_device_ids() {
        let id = r"BTHLE\Dev_a1b2c3d4e5f6\7&1a2b&0&a1b2c3d4e5f6";
        assert_eq!(address_in(id), Some(0xA1B2_C3D4_E5F6));
        assert_eq!(address_in(r"BTHENUM\{0000111E-0000}\7&1"), None);
        assert_eq!(address_in(r"BTHLE\DEV_12"), None);
    }

    #[test]
    fn when_the_next_read_is_due() {
        let soon = Some(Duration::from_secs(4));
        assert_eq!(due(false, None), IDLE_READ);
        assert_eq!(due(true, None), MIN_GAP);
        // A change doesn't wait for the gap.
        assert_eq!(due(true, soon), Duration::from_secs(4));
        assert_eq!(due(false, soon), Duration::from_secs(4));
    }
}
