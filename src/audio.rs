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
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, AudioSessionStateActive,
    AudioSessionStateExpired, ERole, IAudioSessionControl2, IAudioSessionManager2, IMMDevice,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};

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
    /// Playing sound right now (an idle app still has a session and can play).
    pub playing: bool,
    /// The id of the device these sessions are on.
    device: std::rc::Rc<str>,
    sessions: Vec<(ISimpleAudioVolume, Option<IAudioMeterInformation>)>,
    /// The process of each entry in `sessions`.
    session_pids: Vec<u32>,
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
        unsafe { self.volume.GetMute().is_ok_and(|b| b.as_bool()) }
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
    /// Made no sound for 30 seconds or more, even if it keeps a silent
    /// stream open.
    pub fn inactive(&self) -> bool {
        !crate::audiowatch::heard(&self.device, &self.pids).unwrap_or(true)
    }
    /// Playing, and not just holding a silent stream open.
    pub fn audible(&self) -> bool {
        self.playing && !self.inactive()
    }
    /// The live level, also noted as heard (see `inactive`).
    pub fn listen(&self) -> f32 {
        let peak = self.peak();
        crate::audiowatch::note_level(&self.device, &self.pids, peak);
        peak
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
    /// The sessions of these processes only (app rules touch new processes,
    /// not copies of the app that were already playing).
    fn sessions_of<'a>(
        &'a self,
        pids: &'a [u32],
    ) -> impl Iterator<Item = &'a ISimpleAudioVolume> + 'a {
        self.sessions
            .iter()
            .zip(&self.session_pids)
            .filter(move |(_, p)| pids.contains(p))
            .map(|((s, _), _)| s)
    }
    pub fn set_muted_for(&self, pids: &[u32], m: bool) {
        for s in self.sessions_of(pids) {
            unsafe {
                let _ = s.SetMute(m, std::ptr::null());
            }
        }
    }
    pub fn set_volume_for(&self, pids: &[u32], v: f32) {
        for s in self.sessions_of(pids) {
            unsafe {
                let _ = s.SetMasterVolume(v.clamp(0.0, 1.0), std::ptr::null());
            }
        }
    }
}

fn enumerator() -> Option<IMMDeviceEnumerator> {
    // The main thread keeps one; other threads make their own.
    crate::audiowatch::enumerator()
        .or_else(|| unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok() })
}

pub fn device_id(dev: &IMMDevice) -> Option<String> {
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

fn apps_on(dev: &IMMDevice, id: &str) -> Vec<App> {
    let device: std::rc::Rc<str> = id.into();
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
            let state = ctl.GetState().ok();
            if state == Some(AudioSessionStateExpired) {
                continue;
            }
            let active = state == Some(AudioSessionStateActive);
            let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(simple) = ctl.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let meter = ctl.cast::<IAudioMeterInformation>().ok();
            let system = ctl2.IsSystemSoundsSession() == HRESULT(0);
            let pid = ctl2.GetProcessId().unwrap_or(0);
            let exe = if system {
                None
            } else {
                crate::util::exe_of_pid(pid)
            };
            // A session whose program has exited can't play again.
            if !system && exe.is_none() {
                continue;
            }
            let key = if system {
                "system".to_string()
            } else {
                exe.as_deref()
                    .map_or_else(|| format!("pid:{pid}"), |e| e.to_lowercase())
            };
            if let Some(a) = apps.iter_mut().find(|a| a.key == key) {
                a.sessions.push((simple, meter));
                a.session_pids.push(pid);
                a.playing |= active;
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
                playing: active,
                device: device.clone(),
                sessions: vec![(simple, meter)],
                session_pids: vec![pid],
            });
        }
    }
    // Playing apps first, then A to Z, system sounds last.
    apps.sort_by_cached_key(|a| (a.system, !a.audible(), a.name.to_lowercase()));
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
                apps: apps_on(&dev, &id),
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
    /// When it was read, the volume-change generation then, volume, mute.
    static CACHE: Cell<Option<(std::time::Instant, u64, u32, bool)>> = const { Cell::new(None) };
}

fn invalidate() {
    CACHE.with(|c| c.set(None));
    crate::audiowatch::bump_volume();
    // Every volume change Beckon makes passes here: no pop-up for those.
    crate::osd::note_own_change();
}

/// Forgets the cached master volume (after setting it directly).
pub fn forget_cached() {
    invalidate();
}

/// The default output's volume (0..=100) and mute. Cached until Windows
/// reports a change (or for half a second without change notifications).
pub fn master() -> Option<(u32, bool)> {
    let gen = crate::audiowatch::volume_gen();
    if let Some((t, g, v, m)) = CACHE.with(|c| c.get()) {
        let fresh = if crate::audiowatch::live() {
            g == gen
        } else {
            t.elapsed().as_millis() < 500
        };
        if fresh {
            return Some((v, m));
        }
    }
    let (v, m) = crate::system::volume_and_mute()?;
    CACHE.with(|c| c.set(Some((std::time::Instant::now(), gen, v, m))));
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
                let ok = [eConsole, eMultimedia, eCommunications]
                    .iter()
                    .all(|r| cfg.SetDefaultEndpoint(PCWSTR(w.as_ptr()), *r).is_ok());
                if !ok {
                    // E.g. an unplugged device: switching itself still works.
                    tracing::warn!(id, "could not make this device the default");
                }
                ok
            }
            Err(e) => {
                tracing::warn!("default device switching unavailable: {e}");
                DEFAULT_BROKEN.with(|b| b.set(true));
                false
            }
        }
    };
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
            let raw = target.as_ref().map_or(std::ptr::null_mut(), |h| unsafe {
                std::mem::transmute_copy::<HSTRING, *mut c_void>(h)
            });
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

// ---------- Quick per-app volume ----------

/// Apps heard on the default output in the last 30 seconds, playing ones
/// first, without system sounds: at most `max`. Those in `shown` stay, in
/// that order and ahead of new ones, also when they fell silent.
pub fn quick_apps(max: usize, shown: &[String]) -> Vec<App> {
    let mut apps: Vec<App> = devices(false)
        .into_iter()
        .next()
        .map(|d| d.apps)
        .unwrap_or_default();
    apps.retain(|a| !a.system);
    let place = |a: &App| shown.iter().position(|k| *k == a.key);
    apps.retain(|a| place(a).is_some() || !a.inactive());
    apps.sort_by_key(|a| place(a).unwrap_or(usize::MAX));
    apps.truncate(max);
    apps
}

/// The key the mixer uses for a window's app: its program path in lower case.
pub fn key_of_window(hwnd: windows::Win32::Foundation::HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid))
    };
    if pid == 0 {
        return None;
    }
    // Keyed by window and process id together: Windows reuses process ids,
    // but a new process never owns an old process's windows, so a reused id
    // can't pick up a dead app's key.
    let id = (hwnd.0 as isize, pid);
    if let Some(k) = KEYS.with(|c| c.borrow().get(&id).cloned()) {
        return k;
    }
    // A Store app's sound comes from its own process, not from the one that
    // owns the frame around its window.
    let app = crate::icons::app_process_window(hwnd);
    if app == hwnd && crate::util::class_name(hwnd) == "ApplicationFrameWindow" {
        return None; // still starting, or put away: asked again next time
    }
    let k = crate::icons::exe_path(app).map(|e| e.to_lowercase());
    KEYS.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() > 512 {
            m.clear();
        }
        m.insert(id, k.clone());
    });
    k
}

/// Every session of the app with `key`, on every output.
fn sessions_of(key: &str) -> (String, Vec<App>) {
    let mut name = String::new();
    let mut found = Vec::new();
    for d in devices(true) {
        for a in d.apps {
            if a.key == key {
                if name.is_empty() {
                    name.clone_from(&a.name);
                }
                found.push(a);
            }
        }
    }
    (name, found)
}

/// The app with `key`'s audio sessions on every output (not system sounds).
///
/// Listing every device and every session takes milliseconds, and most apps
/// have none: which ones do is remembered until a session comes, goes, starts
/// or stops.
pub fn app_sessions(key: &str) -> Vec<App> {
    type Known = (u64, std::time::Instant, Vec<String>);
    thread_local! {
        static KNOWN: RefCell<Option<Known>> = const { RefCell::new(None) };
    }
    let gen = crate::audiowatch::sessions_gen();
    let silent = crate::audiowatch::live()
        && KNOWN.with_borrow(|k| {
            k.as_ref().is_some_and(|(at_gen, at, keys)| {
                *at_gen == gen && at.elapsed().as_secs() < 60 && !keys.iter().any(|k| k == key)
            })
        });
    if silent {
        return Vec::new();
    }
    let mut apps: Vec<App> = devices(true).into_iter().flat_map(|d| d.apps).collect();
    let keys = apps.iter().map(|a| a.key.clone()).collect();
    KNOWN.set(Some((gen, std::time::Instant::now(), keys)));
    apps.retain(|a| a.key == key && !a.system);
    apps
}

/// Call after changing an app's volume or mute directly, so the bar's mute
/// marks catch up.
pub fn app_changed() {
    invalidate_muted();
}

/// What the bar shows after an app's volume changed: name, percent, muted.
pub struct AppLevel {
    pub name: String,
    pub volume: u32,
    pub muted: bool,
}

/// `sessions_of` for wheel steps: finding an app's sessions lists every
/// device and every session on it, and a turn of the wheel asks many times
/// in a row. The answer is kept for two seconds, or until a session comes
/// or goes.
fn sessions_recent(key: &str) -> (String, std::rc::Rc<Vec<App>>) {
    type Kept = (
        String,
        std::time::Instant,
        u64,
        String,
        std::rc::Rc<Vec<App>>,
    );
    thread_local! {
        static RECENT: RefCell<Option<Kept>> = const { RefCell::new(None) };
    }
    let gen = crate::audiowatch::sessions_gen();
    let kept = RECENT.with(|r| {
        r.borrow().as_ref().and_then(|(k, at, g, name, apps)| {
            (k == key && *g == gen && at.elapsed() < std::time::Duration::from_secs(2))
                .then(|| (name.clone(), apps.clone()))
        })
    });
    if let Some(kept) = kept {
        return kept;
    }
    let (name, apps) = sessions_of(key);
    let apps = std::rc::Rc::new(apps);
    RECENT.with(|r| {
        *r.borrow_mut() = Some((
            key.to_string(),
            std::time::Instant::now(),
            gen,
            name.clone(),
            apps.clone(),
        ))
    });
    (name, apps)
}

/// Changes the volume of the app with `key` by `delta` percent. None when the
/// app has no audio session (it never opened a sound device).
pub fn nudge_app(key: &str, delta: i32) -> Option<AppLevel> {
    let (name, apps) = sessions_recent(key);
    let first = apps.first()?;
    let v = ((first.volume() * 100.0).round() as i32 + delta).clamp(0, 100);
    for a in apps.iter() {
        a.set_volume(v as f32 / 100.0);
    }
    invalidate_muted();
    Some(AppLevel {
        name,
        volume: v as u32,
        muted: first.muted(),
    })
}

/// Mutes or unmutes the app with `key` everywhere.
pub fn toggle_app_mute(key: &str) -> Option<AppLevel> {
    let (name, apps) = sessions_of(key);
    let first = apps.first()?;
    let m = !first.muted();
    for a in &apps {
        a.set_muted(m);
    }
    invalidate_muted();
    Some(AppLevel {
        name,
        volume: (first.volume() * 100.0).round() as u32,
        muted: m,
    })
}

thread_local! {
    /// Session and level generations the muted list was read at.
    static MUTED_GEN: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Whether the app with `key` is muted, from a list refreshed when sessions change.
pub fn app_muted(key: &str) -> bool {
    // With change notifications the list is re-read only after a session
    // changed (and once a minute just in case); without them every 1.5 s.
    let gen = (
        crate::audiowatch::sessions_gen(),
        crate::audiowatch::levels_gen(),
    );
    let live = crate::audiowatch::live();
    let stale = MUTED_GEN.with(|g| g.get()) != gen && live
        || MUTED.with(|c| {
            c.borrow()
                .as_ref()
                .is_none_or(|(t, _)| t.elapsed().as_millis() >= if live { 60_000 } else { 1500 })
        });
    if stale {
        let mut keys = Vec::new();
        // Mostly no app is muted. Only then is it worth opening every device
        // and looking up every app to see which one it is.
        let list = match crate::audiowatch::any_muted() {
            Some(false) => Vec::new(),
            _ => devices(true),
        };
        for d in list {
            for a in d.apps {
                if !a.system && a.muted() && !keys.contains(&a.key) {
                    keys.push(a.key.clone());
                }
            }
        }
        MUTED.with(|c| *c.borrow_mut() = Some((std::time::Instant::now(), keys)));
        MUTED_GEN.with(|g| g.set(gen));
    }
    MUTED.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|(_, k)| k.iter().any(|x| x == key))
    })
}

/// True if the muted-apps list changed since the last call (for repainting).
pub fn muted_changed() -> bool {
    let now: Vec<String> = {
        app_muted("");
        MUTED.with(|c| {
            c.borrow()
                .as_ref()
                .map(|(_, k)| k.clone())
                .unwrap_or_default()
        })
    };
    LAST_MUTED.with(|c| {
        let mut last = c.borrow_mut();
        if *last != now {
            *last = now;
            true
        } else {
            false
        }
    })
}

fn invalidate_muted() {
    MUTED.with(|c| *c.borrow_mut() = None);
}

thread_local! {
    static KEYS: RefCell<std::collections::HashMap<(isize, u32), Option<String>>> =
        RefCell::new(std::collections::HashMap::new());
    static MUTED: RefCell<Option<(std::time::Instant, Vec<String>)>> = const { RefCell::new(None) };
    static LAST_MUTED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

// ---------- Output and input endpoints, for the volume icon's menu ----------

/// An active sound device: id, name and whether it is the default.
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// Active playback (`input` false) or recording (`input` true) devices.
pub fn endpoints(input: bool) -> Vec<Endpoint> {
    use windows::Win32::Media::Audio::eCapture;
    let flow = if input { eCapture } else { eRender };
    let Some(e) = enumerator() else {
        return Vec::new();
    };
    unsafe {
        let default_id = e
            .GetDefaultAudioEndpoint(flow, eMultimedia)
            .ok()
            .and_then(|d| device_id(&d));
        let Ok(coll) = e.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let Some(id) = device_id(&dev) else { continue };
            out.push(Endpoint {
                default: default_id.as_deref() == Some(id.as_str()),
                name: device_name(&dev),
                id,
            });
        }
        out
    }
}

/// Programs recording from any microphone right now (active capture
/// sessions), as file names without ".exe". Leaves out audio-routing apps
/// that always record (Elgato Wave Link, VoiceMeeter) and Beckon itself.
pub fn recording_apps() -> Vec<String> {
    use windows::Win32::Media::Audio::eCapture;
    const ALWAYS_ON: [&str; 4] = ["wavelink", "wave link", "voicemeeter", "elgato"];
    let mut out: Vec<String> = Vec::new();
    let Some(e) = enumerator() else {
        return out;
    };
    let me = std::process::id();
    unsafe {
        let Ok(coll) = e.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(list) = mgr.GetSessionEnumerator() else {
                continue;
            };
            for j in 0..list.GetCount().unwrap_or(0) {
                let Ok(ctl) = list.GetSession(j) else {
                    continue;
                };
                if ctl.GetState().ok() != Some(AudioSessionStateActive) {
                    continue;
                }
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if ctl2.IsSystemSoundsSession() == HRESULT(0) {
                    continue;
                }
                let pid = ctl2.GetProcessId().unwrap_or(0);
                if pid == 0 || pid == me {
                    continue;
                }
                let Some(exe) = crate::util::exe_of_pid(pid) else {
                    continue;
                };
                let name = std::path::Path::new(&exe)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let lower = exe.to_lowercase();
                if name.is_empty() || ALWAYS_ON.iter().any(|a| lower.contains(a)) {
                    continue;
                }
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

fn default_mic() -> Option<IAudioEndpointVolume> {
    use windows::Win32::Media::Audio::eCapture;
    unsafe {
        enumerator()?
            .GetDefaultAudioEndpoint(eCapture, eCommunications)
            .ok()?
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .ok()
    }
}

/// Whether the default microphone is muted; None without a microphone.
pub fn mic_muted() -> Option<bool> {
    unsafe { default_mic()?.GetMute().ok().map(|b| b.as_bool()) }
}

pub fn set_mic_muted(m: bool) {
    if let Some(v) = default_mic() {
        unsafe {
            let _ = v.SetMute(m, std::ptr::null());
        }
    }
}

/// The default output's volume as 0..=100, and sets it directly.
/// One output's volume by device ID. False if the device isn't there.
pub fn set_device_volume(id: &str, v: u32) -> bool {
    let ok = crate::system::set_device_volume(id, v);
    invalidate();
    ok
}

pub fn set_master(v: u32) {
    crate::system::set_volume(v.min(100));
    invalidate();
}
