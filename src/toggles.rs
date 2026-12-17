//! Real quick toggles for quick settings: Wi-Fi, Bluetooth, night light,
//! Do not disturb and HDR.
//!
//! - Wi-Fi and Bluetooth use the documented radio API (Windows.Devices.Radios),
//!   on a worker thread because it is asynchronous.
//! - HDR uses the documented display configuration API, per monitor.
//! - Night light and Do not disturb have no public API: night light rewrites
//!   the same settings blob the Settings app writes, and Do not disturb sets the
//!   shell's quiet-hours state. Both report failure so the caller can open the
//!   matching Settings page instead.

use std::sync::Mutex;

use windows::core::w;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes,
    QueryDisplayConfig, DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, LUID};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_BINARY, RRF_RT_REG_BINARY,
};

// ---------- Wi-Fi and Bluetooth ----------

/// Last known radio states: (Wi-Fi, Bluetooth). None until read, or no radio.
static RADIOS: Mutex<(Option<bool>, Option<bool>)> = Mutex::new((None, None));

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RadioId {
    WiFi,
    Bluetooth,
}

/// The cached state of a radio; `refresh_radios` updates it in the background.
pub fn radio(id: RadioId) -> Option<bool> {
    let r = RADIOS.lock().ok()?;
    match id {
        RadioId::WiFi => r.0,
        RadioId::Bluetooth => r.1,
    }
}

fn read_radios() -> windows::core::Result<(Option<bool>, Option<bool>)> {
    let list = Radio::GetRadiosAsync()?.join()?;
    let (mut wifi, mut bt) = (None, None);
    for i in 0..list.Size()? {
        let r = list.GetAt(i)?;
        let on = r.State()? == RadioState::On;
        match r.Kind()? {
            RadioKind::WiFi => wifi = Some(wifi.unwrap_or(false) || on),
            RadioKind::Bluetooth => bt = Some(bt.unwrap_or(false) || on),
            _ => {}
        }
    }
    Ok((wifi, bt))
}

/// Reads the radio states on a worker thread; `done` runs there afterwards.
pub fn refresh_radios(done: fn()) {
    let _ = std::thread::Builder::new()
        .name("beckon-radios".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            match read_radios() {
                Ok(s) => {
                    if let Ok(mut r) = RADIOS.lock() {
                        *r = s;
                    }
                    done();
                }
                Err(e) => tracing::warn!("radios not readable: {e}"),
            }
        });
}

/// Switches a radio on or off on a worker thread. The cached state flips at
/// once so the tile follows; `done` runs after Windows answered.
pub fn toggle_radio(id: RadioId, done: fn()) {
    let want = !radio(id).unwrap_or(false);
    if let Ok(mut r) = RADIOS.lock() {
        match id {
            RadioId::WiFi => r.0 = Some(want),
            RadioId::Bluetooth => r.1 = Some(want),
        }
    }
    let _ = std::thread::Builder::new()
        .name("beckon-radios".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let kind = match id {
                RadioId::WiFi => RadioKind::WiFi,
                RadioId::Bluetooth => RadioKind::Bluetooth,
            };
            let state = if want {
                RadioState::On
            } else {
                RadioState::Off
            };
            let result = (|| -> windows::core::Result<()> {
                let _ = Radio::RequestAccessAsync()?.join();
                let list = Radio::GetRadiosAsync()?.join()?;
                for i in 0..list.Size()? {
                    let r = list.GetAt(i)?;
                    if r.Kind()? == kind {
                        let _ = r.SetStateAsync(state)?.join()?;
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                tracing::warn!("radio toggle failed: {e}");
            }
            if let Ok(s) = read_radios() {
                if let Ok(mut r) = RADIOS.lock() {
                    *r = s;
                }
            }
            done();
        });
}

// ---------- Night light ----------

const NIGHT_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\CloudStore\\Store\\DefaultAccount\\Current\\default$windows.data.bluelightreduction.bluelightreductionstate\\windows.data.bluelightreduction.bluelightreductionstate");

fn night_blob() -> Option<Vec<u8>> {
    unsafe {
        let mut len = 0u32;
        if RegGetValueW(
            HKEY_CURRENT_USER,
            NIGHT_KEY,
            w!("Data"),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut len),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            NIGHT_KEY,
            w!("Data"),
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        buf.truncate(len as usize);
        Some(buf)
    }
}

/// Whether night light is on. None if its settings can't be read.
pub fn night_light() -> Option<bool> {
    let b = night_blob()?;
    night_flag_at(&b).map(|i| b[i] == 0x15)
}

/// Where the on/off flag is: right after the 2A 2B 0E marker (byte 18 in the
/// usual layout; the timestamp before it can be a byte longer or shorter).
fn night_flag_at(b: &[u8]) -> Option<usize> {
    if b.len() > 18 && (b[18] == 0x13 || b[18] == 0x15) {
        return Some(18);
    }
    b.windows(4)
        .position(|w| {
            w[0] == 0x2A && w[1] == 0x2B && w[2] == 0x0E && (w[3] == 0x13 || w[3] == 0x15)
        })
        .map(|p| p + 3)
}

/// Pure blob edit: night light's state flag sits at byte 18 (0x15 on, 0x13
/// off), and the "on" form carries two extra bytes at 23. The timestamp at
/// 10..15 must move forward for Windows to apply the change.
fn flip_night_blob(b: &[u8]) -> Option<Vec<u8>> {
    let f = night_flag_at(b)?;
    let ins = f + 5;
    if b.len() < ins + 2 {
        return None;
    }
    let mut out = if b[f] == 0x15 {
        let mut v = b[..ins].to_vec();
        v.extend_from_slice(&b[ins + 2..]);
        v[f] = 0x13;
        v
    } else {
        let mut v = b[..ins].to_vec();
        v.extend_from_slice(&[0x10, 0x00]);
        v.extend_from_slice(&b[ins..]);
        v[f] = 0x15;
        v
    };
    if let Some(b) = out[10..15].iter_mut().find(|b| **b != 0xFF) {
        *b += 1;
    }
    Some(out)
}

/// Turns night light on or off. False if the settings blob wasn't understood.
pub fn toggle_night_light() -> bool {
    let Some(blob) = night_blob() else {
        tracing::warn!("night light: no saved state (turn it on once in Settings first)");
        return false;
    };
    if blob.len() < 20 {
        // Windows keeps only a stub until night light has been switched on once.
        tracing::warn!(
            len = blob.len(),
            "night light: never used on this PC yet; turn it on once in Settings, then the tile works"
        );
        return false;
    }
    let Some(new) = flip_night_blob(&blob) else {
        let head: String = blob.iter().take(40).map(|b| format!("{b:02x} ")).collect();
        tracing::warn!(len = blob.len(), %head, "night light: state format not understood");
        return false;
    };
    let ok = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            NIGHT_KEY,
            w!("Data"),
            REG_BINARY.0,
            Some(new.as_ptr() as *const _),
            new.len() as u32,
        ) == ERROR_SUCCESS
    };
    if !ok {
        tracing::warn!("night light: could not write its state");
    }
    ok
}

// ---------- Do not disturb ----------

/// The shell's quiet-hours (Focus assist / Do not disturb) state name.
const WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED: u64 = 0x0D83_063E_A3BF_1C75;

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryWnfStateData(
        state: *const u64,
        type_id: *const std::ffi::c_void,
        scope: *const std::ffi::c_void,
        change_stamp: *mut u32,
        buffer: *mut std::ffi::c_void,
        size: *mut u32,
    ) -> i32;
    fn NtUpdateWnfStateData(
        state: *const u64,
        buffer: *const std::ffi::c_void,
        length: u32,
        type_id: *const std::ffi::c_void,
        scope: *const std::ffi::c_void,
        matching_stamp: u32,
        check_stamp: u32,
    ) -> i32;
}

/// Whether Do not disturb is on (any quiet-hours profile active).
pub fn dnd() -> Option<bool> {
    let state = WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED;
    let mut stamp = 0u32;
    let mut value = 0u32;
    let mut size = 4u32;
    let st = unsafe {
        NtQueryWnfStateData(
            &state,
            std::ptr::null(),
            std::ptr::null(),
            &mut stamp,
            &mut value as *mut u32 as *mut _,
            &mut size,
        )
    };
    (st >= 0).then_some(size >= 4 && value != 0)
}

/// Turns Do not disturb on ("alarms only") or off. False if Windows refused.
pub fn toggle_dnd() -> bool {
    let Some(on) = dnd() else { return false };
    let state = WNF_SHEL_QUIETHOURS_ACTIVE_PROFILE_CHANGED;
    let value: u32 = if on { 0 } else { 2 };
    let st = unsafe {
        NtUpdateWnfStateData(
            &state,
            &value as *const u32 as *const _,
            4,
            std::ptr::null(),
            std::ptr::null(),
            0,
            0,
        )
    };
    if st < 0 {
        tracing::warn!(status = st, "do not disturb toggle refused");
    }
    st >= 0 && dnd() == Some(!on)
}

// ---------- HDR ----------

/// A monitor that supports HDR.
#[derive(Debug, Clone)]
pub struct HdrDisplay {
    pub name: String,
    pub on: bool,
    adapter: LUID,
    id: u32,
}

/// Monitors that support HDR, with whether it is on.
pub fn hdr_displays() -> Vec<HdrDisplay> {
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return out;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let (adapter, id) = (p.targetInfo.adapterId, p.targetInfo.id);
            let mut info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: adapter,
                    id,
                },
                ..Default::default()
            };
            // Windows 11 24H2+: the _2 query tells HDR apart from SDR wide colour
            // (Auto Color Management), which also sets "advanced color".
            let mut info2 = AdvancedColorInfo2 {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_TYPE(15),
                    size: std::mem::size_of::<AdvancedColorInfo2>() as u32,
                    adapterId: adapter,
                    id,
                },
                bits: 0,
                color_encoding: 0,
                bits_per_channel: 0,
                active_color_mode: 0,
            };
            let (supported, enabled) = if DisplayConfigGetDeviceInfo(&mut info2.header) == 0 {
                // highDynamicRangeSupported (bit 4); activeColorMode 2 = HDR.
                (info2.bits & (1 << 4) != 0, info2.active_color_mode == 2)
            } else {
                if DisplayConfigGetDeviceInfo(&mut info.header) != 0 {
                    continue;
                }
                let bits = info.Anonymous.value;
                // wideColorEnforced (bit 2) means SDR colour management, not HDR.
                (bits & 1 != 0 && bits & 4 == 0, bits & 2 != 0)
            };
            if !supported {
                continue;
            }
            let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: adapter,
                    id,
                },
                ..Default::default()
            };
            let label = if DisplayConfigGetDeviceInfo(&mut name.header) == 0 {
                let w = &name.monitorFriendlyDeviceName;
                let n = w.iter().position(|c| *c == 0).unwrap_or(w.len());
                String::from_utf16_lossy(&w[..n])
            } else {
                String::new()
            };
            out.push(HdrDisplay {
                name: if label.is_empty() {
                    format!("Display {}", out.len() + 1)
                } else {
                    label
                },
                on: enabled,
                adapter,
                id,
            });
        }
    }
    out
}

/// Turns HDR on or off for a display. True if Windows accepted it.
pub fn set_hdr(d: &HdrDisplay, on: bool) -> bool {
    // Windows 11 24H2+: DISPLAYCONFIG_DEVICE_INFO_SET_HDR_STATE switches HDR
    // itself (the older call can mean SDR colour management there).
    let hdr = SetHdrState {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_TYPE(16),
            size: std::mem::size_of::<SetHdrState>() as u32,
            adapterId: d.adapter,
            id: d.id,
        },
        enable: on as u32,
    };
    if unsafe { DisplayConfigSetDeviceInfo(&hdr.header) } == 0 {
        return true;
    }
    let mut set = DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
            size: std::mem::size_of::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>() as u32,
            adapterId: d.adapter,
            id: d.id,
        },
        ..Default::default()
    };
    set.Anonymous.value = on as u32;
    unsafe { DisplayConfigSetDeviceInfo(&set.header) == 0 }
}

#[cfg(test)]
mod tests {
    use super::flip_night_blob;

    #[test]
    fn night_blob_round_trips() {
        let mut off: Vec<u8> = (0..41u8).collect();
        off[18] = 0x13;
        off[10] = 5;
        let on = flip_night_blob(&off).unwrap();
        assert_eq!(on.len(), 43);
        assert_eq!(on[18], 0x15);
        assert_eq!(&on[23..25], &[0x10, 0x00]);
        assert_eq!(on[10], 6);
        let back = flip_night_blob(&on).unwrap();
        assert_eq!(back.len(), 41);
        assert_eq!(back[18], 0x13);
        assert_eq!(&back[23..], &off[23..]);
    }
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2 (not in windows-rs yet).
#[repr(C)]
struct AdvancedColorInfo2 {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    bits: u32,
    color_encoding: u32,
    bits_per_channel: u32,
    active_color_mode: u32,
}

/// DISPLAYCONFIG_SET_HDR_STATE (not in windows-rs yet).
#[repr(C)]
struct SetHdrState {
    header: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_HEADER,
    enable: u32,
}
