//! Sound devices and the apps playing on them, for the volume mixer.
//!
//! Uses the Core Audio APIs (endpoints, sessions, peak meters). Two
//! undocumented Windows interfaces, the same ones other mixers use, add:
//! - `IPolicyConfig`: make a device the default output.
//! - `AudioPolicyConfig`: send one app to a chosen output ("Play on").
//!
//! Both are optional: if Windows refuses them, `can_set_default` /
//! `can_route_apps` turn false and the mixer hides those actions.

#![allow(non_snake_case)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;

use windows::core::{interface, IUnknown, Interface, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, AudioSessionStateExpired, ERole,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// An app (all its audio sessions on one device), or Windows' system sounds.
pub struct App {
    /// Stable key: the program's path in lower case, or "system".
    pub key: String,
    pub name: String,
    /// The program's path, for its icon.
    pub exe: Option<String>,
    pub pids: Vec<u32>,
    pub system: bool,
    sessions: Vec<(ISimpleAudioVolume, Option<IAudioMeterInformation>)>,
}

pub struct Device {
    pub id: String,
    pub name: String,
    pub default: bool,
    pub apps: Vec<App>,
    volume: IAudioEndpointVolume,
    meter: Option<IAudioMeterInformation>,
}

impl Device {
    pub fn volume(&self) -> f32 {
        unsafe { self.volume.GetMasterVolumeLevelScalar().unwrap_or(0.0) }
    }
    pub fn muted(&self) -> bool {
        unsafe { self.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false) }
    }
    pub fn peak(&self) -> f32 {
        self.meter
            .as_ref()
            .and_then(|m| unsafe { m.GetPeakValue().ok() })
            .unwrap_or(0.0)
    }
    pub fn set_volume(&self, v: f32) {
        unsafe {
            let _ = self
                .volume
                .SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
            if v > 0.0 {
                let _ = self.volume.SetMute(false, std::ptr::null());
            }
        }
        invalidate();
    }
    pub fn set_muted(&self, m: bool) {
        unsafe {
            let _ = self.volume.SetMute(m, std::ptr::null());
        }
        invalidate();
    }
}

impl App {
    pub fn volume(&self) -> f32 {
        self.sessions
            .first()
            .and_then(|(s, _)| unsafe { s.GetMasterVolume().ok() })
            .unwrap_or(0.0)
    }
    pub fn muted(&self) -> bool {
        self.sessions
            .first()
            .and_then(|(s, _)| unsafe { s.GetMute().ok() })
            .is_some_and(|b| b.as_bool())
    }
    pub fn peak(&self) -> f32 {
        self.sessions
            .iter()
            .filter_map(|(_, m)| m.as_ref().and_then(|m| unsafe { m.GetPeakValue().ok() }))
            .fold(0.0, f32::max)
    }
    pub fn set_volume(&self, v: f32) {
        for (s, _) in &self.sessions {
            unsafe {
                let _ = s.SetMasterVolume(v.clamp(0.0, 1.0), std::ptr::null());
                if v > 0.0 {
                    let _ = s.SetMute(false, std::ptr::null());
                }
            }
        }
    }
    pub fn set_muted(&self, m: bool) {
        for (s, _) in &self.sessions {
            unsafe {
                let _ = s.SetMute(m, std::ptr::null());
            }
        }
    }
}

fn enumerator() -> Option<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() }
}

fn device_id(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let p = dev.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn device_name(dev: &IMMDevice) -> String {
    unsafe {
        dev.OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME))
            .ok()
            .and_then(|v| {
                let p = PropVariantToStringAlloc(&v).ok()?;
                let s = p.to_string().ok();
                CoTaskMemFree(Some(p.0 as *const c_void));
                s
            })
            .unwrap_or_else(|| "Speakers".into())
    }
}

pub fn exe_of_pid(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn apps_on(dev: &IMMDevice) -> Vec<App> {
    let mut apps: Vec<App> = Vec::new();
    unsafe {
        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return apps;
        };
        let Ok(list) = mgr.GetSessionEnumerator() else {
            return apps;
        };
        let n = list.GetCount().unwrap_or(0);
        for i in 0..n {
            let Ok(ctl) = list.GetSession(i) else {
                continue;
            };
            if ctl.GetState().is_ok_and(|s| s == AudioSessionStateExpired) {
                continue;
            }
            let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(simple) = ctl.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let meter = ctl.cast::<IAudioMeterInformation>().ok();
            let system = ctl2.IsSystemSoundsSession() == HRESULT(0);
            let pid = ctl2.GetProcessId().unwrap_or(0);
            let exe = if system { None } else { exe_of_pid(pid) };
            if !system && exe.is_none() && pid == 0 {
                continue;
            }
            let key = if system {
                "system".to_string()
            } else {
                exe.as_deref()
                    .map(|e| e.to_lowercase())
                    .unwrap_or_else(|| format!("pid:{pid}"))
            };
            if let Some(a) = apps.iter_mut().find(|a| a.key == key) {
                a.sessions.push((simple, meter));
                if !a.pids.contains(&pid) {
                    a.pids.push(pid);
                }
                continue;
            }
            let name = if system {
                "System sounds".to_string()
            } else {
                let shown = ctl
                    .GetDisplayName()
                    .ok()
                    .and_then(|p| {
                        let s = p.to_string().ok();
                        CoTaskMemFree(Some(p.0 as *const c_void));
                        s
                    })
                    .filter(|s| !s.is_empty() && !s.starts_with('@'));
                shown.unwrap_or_else(|| match &exe {
                    Some(e) => crate::pins::for_path(e).name,
                    None => format!("Process {pid}"),
                })
            };
            apps.push(App {
                key,
                name,
                exe,
                pids: vec![pid],
                system,
                sessions: vec![(simple, meter)],
            });
        }
    }
    // Apps A to Z, system sounds last.
    apps.sort_by_key(|a| (a.system, a.name.to_lowercase()));
    apps
}

/// The output devices (all active ones, or only the default) with their apps.
pub fn devices(all: bool) -> Vec<Device> {
    let Some(e) = enumerator() else {
        return Vec::new();
    };
    unsafe {
        let default_id = e
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .ok()
            .and_then(|d| device_id(&d));
        let Ok(coll) = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let Some(id) = device_id(&dev) else { continue };
            let is_default = default_id.as_deref() == Some(id.as_str());
            if !all && !is_default {
                continue;
            }
            let Ok(volume) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else {
                continue;
            };
            let meter = dev
                .Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
                .ok();
            out.push(Device {
                name: device_name(&dev),
                apps: apps_on(&dev),
                id,
                default: is_default,
                volume,
                meter,
            });
        }
        // The default device first.
        out.sort_by_key(|d| !d.default);
        out
    }
}

// ---------- The default device's level, for the bar icon ----------

thread_local! {
    static CACHE: Cell<Option<(std::time::Instant, u32, bool)>> = const { Cell::new(None) };
}

fn invalidate() {
    CACHE.with(|c| c.set(None));
}

/// The default output's volume (0..=100) and mute, cached for half a second.
pub fn master() -> Option<(u32, bool)> {
    if let Some((t, v, m)) = CACHE.with(|c| c.get()) {
        if t.elapsed().as_millis() < 500 {
            return Some((v, m));
        }
    }
    let v = crate::system::volume()?;
    let m = crate::system::muted();
    CACHE.with(|c| c.set(Some((std::time::Instant::now(), v, m))));
    Some((v, m))
}

/// Changes the default output's volume by `delta` percent.
pub fn nudge_master(delta: i32) {
    if let Some(v) = crate::system::volume() {
        crate::system::set_volume((v as i32 + delta).clamp(0, 100) as u32);
    }
    invalidate();
}

pub fn toggle_master_mute() {
    crate::system::toggle_mute();
    invalidate();
}

/// Segoe Fluent glyph for a volume level.
pub fn glyph(volume: u32, muted: bool) -> char {
    match (muted, volume) {
        (true, _) | (_, 0) => '\u{E74F}',
        (_, 1..=33) => '\u{E993}',
        (_, 34..=66) => '\u{E994}',
        _ => '\u{E995}',
    }
}

// ---------- Default device (IPolicyConfig) ----------

#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn GetMixFormat(&self) -> HRESULT;
    fn GetDeviceFormat(&self) -> HRESULT;
    fn ResetDeviceFormat(&self) -> HRESULT;
    fn SetDeviceFormat(&self) -> HRESULT;
    fn GetProcessingPeriod(&self) -> HRESULT;
    fn SetProcessingPeriod(&self) -> HRESULT;
    fn GetShareMode(&self) -> HRESULT;
    fn SetShareMode(&self) -> HRESULT;
    fn GetPropertyValue(&self) -> HRESULT;
    fn SetPropertyValue(&self) -> HRESULT;
    fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
    fn SetEndpointVisibility(&self) -> HRESULT;
}

const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

thread_local! {
    static DEFAULT_BROKEN: Cell<bool> = const { Cell::new(false) };
    static ROUTE_BROKEN: Cell<bool> = const { Cell::new(false) };
    static FACTORY: RefCell<Option<IAudioPolicyConfigFactory>> = const { RefCell::new(None) };
}

pub fn can_set_default() -> bool {
    !DEFAULT_BROKEN.with(|b| b.get())
}

/// Makes `id` the default output (for apps, games and calls).
pub fn set_default(id: &str) -> bool {
    let ok = unsafe {
        let cfg: windows::core::Result<IPolicyConfig> =
            CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL);
        match cfg {
            Ok(cfg) => {
                let w = HSTRING::from(id);
                [eConsole, eMultimedia, eCommunications]
                    .iter()
                    .all(|r| cfg.SetDefaultEndpoint(PCWSTR(w.as_ptr()), *r).is_ok())
            }
            Err(e) => {
                tracing::warn!("default device switching unavailable: {e}");
                false
            }
        }
    };
    if !ok {
        DEFAULT_BROKEN.with(|b| b.set(true));
    }
    invalidate();
    ok
}

// ---------- Per-app output (AudioPolicyConfig) ----------

/// Windows.Media.Internal.AudioPolicyConfig's activation factory (Windows 10
/// 21H2 and later). The first entries are IInspectable's and placeholders
/// for methods Beckon doesn't call; only their count matters.
#[interface("ab3d4648-e242-459f-b02f-541c70306324")]
unsafe trait IAudioPolicyConfigFactory: IUnknown {
    fn GetIids(&self) -> HRESULT;
    fn GetRuntimeClassName(&self) -> HRESULT;
    fn GetTrustLevel(&self) -> HRESULT;
    fn add_CtxVolumeChange(&self) -> HRESULT;
    fn remove_CtxVolumeChanged(&self) -> HRESULT;
    fn add_RingerVibrateStateChanged(&self) -> HRESULT;
    fn remove_RingerVibrateStateChange(&self) -> HRESULT;
    fn SetVolumeGroupGainForId(&self) -> HRESULT;
    fn GetVolumeGroupGainForId(&self) -> HRESULT;
    fn GetActiveVolumeGroupForEndpointId(&self) -> HRESULT;
    fn GetVolumeGroupsForEndpoint(&self) -> HRESULT;
    fn GetCurrentVolumeContext(&self) -> HRESULT;
    fn SetVolumeGroupMuteForId(&self) -> HRESULT;
    fn GetVolumeGroupMuteForId(&self) -> HRESULT;
    fn SetRingerVibrateState(&self) -> HRESULT;
    fn GetRingerVibrateState(&self) -> HRESULT;
    fn SetPreferredChatApplication(&self) -> HRESULT;
    fn ResetPreferredChatApplication(&self) -> HRESULT;
    fn GetPreferredChatApplication(&self) -> HRESULT;
    fn GetCurrentChatApplications(&self) -> HRESULT;
    fn add_ChatContextChanged(&self) -> HRESULT;
    fn remove_ChatContextChanged(&self) -> HRESULT;
    fn SetPersistedDefaultAudioEndpoint(
        &self,
        pid: u32,
        flow: i32,
        role: i32,
        device: *mut c_void,
    ) -> HRESULT;
    fn GetPersistedDefaultAudioEndpoint(
        &self,
        pid: u32,
        flow: i32,
        role: i32,
        device: *mut *mut c_void,
    ) -> HRESULT;
    fn ClearAllPersistedApplicationDefaultEndpoints(&self) -> HRESULT;
}

fn factory() -> Option<IAudioPolicyConfigFactory> {
    if ROUTE_BROKEN.with(|b| b.get()) {
        return None;
    }
    if let Some(f) = FACTORY.with(|f| f.borrow().clone()) {
        return Some(f);
    }
    let f: windows::core::Result<IAudioPolicyConfigFactory> = unsafe {
        windows::Win32::System::WinRT::RoGetActivationFactory(&HSTRING::from(
            "Windows.Media.Internal.AudioPolicyConfig",
        ))
    };
    match f {
        Ok(f) => {
            FACTORY.with(|c| *c.borrow_mut() = Some(f.clone()));
            Some(f)
        }
        Err(e) => {
            tracing::warn!("per-app output unavailable: {e}");
            ROUTE_BROKEN.with(|b| b.set(true));
            None
        }
    }
}

pub fn can_route_apps() -> bool {
    !ROUTE_BROKEN.with(|b| b.get())
}

/// The form AudioPolicyConfig expects for a render endpoint id.
fn policy_device_id(id: &str) -> String {
    format!(r"\\?\SWD#MMDEVAPI#{id}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}")
}

/// Sends every process of an app to device `id`, or back to the Windows
/// default with None. Returns false if Windows refused.
pub fn route_app(pids: &[u32], id: Option<&str>) -> bool {
    let Some(f) = factory() else {
        return false;
    };
    let target = id.map(|i| HSTRING::from(policy_device_id(i)));
    let mut ok = true;
    for &pid in pids {
        for role in [eConsole, eMultimedia] {
            let raw = target
                .as_ref()
                .map(|h| unsafe { std::mem::transmute_copy::<HSTRING, *mut c_void>(h) })
                .unwrap_or(std::ptr::null_mut());
            let hr = unsafe { f.SetPersistedDefaultAudioEndpoint(pid, eRender.0, role.0, raw) };
            if hr.is_err() {
                tracing::warn!(pid, "per-app output refused: {hr:?}");
                ok = false;
            }
        }
    }
    ok
}

/// The device an app was sent to with `route_app`, if any (Windows' form, or None).
pub fn routed_to(pid: u32) -> Option<String> {
    let f = factory()?;
    let mut out: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { f.GetPersistedDefaultAudioEndpoint(pid, eRender.0, eMultimedia.0, &mut out) };
    if hr.is_err() || out.is_null() {
        return None;
    }
    // Take ownership of the returned HSTRING.
    let h: HSTRING = unsafe { std::mem::transmute(out) };
    let s = String::from_utf16_lossy(&h);
    (!s.is_empty()).then_some(s)
}

/// True if `policy_id` (from `routed_to`) names device `id`.
pub fn same_device(policy_id: &str, id: &str) -> bool {
    policy_id.to_lowercase().contains(&id.to_lowercase())
}
