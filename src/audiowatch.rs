//! Audio change notifications, so nothing has to poll the sound devices.
//!
//! Windows calls these objects (on its own threads) when the default output's
//! volume or mute changes, when devices come, go or change default, and when
//! an app's audio session appears, changes volume/mute, starts or stops. Each
//! callback only bumps a generation counter and posts WM_BECKON_AUDIO to the
//! main window; the main thread then re-reads what changed, once per burst.
//!
//! Readers compare generations: `volume_gen` for the default output's level,
//! `sessions_gen` for playback sessions (apps' mute marks, app rules) and
//! `capture_gen` for recording sessions (the mic dot).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY, WPARAM};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    eAll, eCapture, eConsole, eRender, AudioSessionDisconnectReason, AudioSessionState, EDataFlow,
    ERole, IAudioSessionControl, IAudioSessionEvents, IAudioSessionEvents_Impl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows_core::{implement, Ref, BOOL, GUID};

/// Posted to the main window when anything audio changed.
pub const WM_BECKON_AUDIO: u32 = WM_APP + 70;

static VOLUME_GEN: AtomicU64 = AtomicU64::new(1);
static SESSIONS_GEN: AtomicU64 = AtomicU64::new(1);
static LEVELS_GEN: AtomicU64 = AtomicU64::new(1);
static CAPTURE_GEN: AtomicU64 = AtomicU64::new(1);
static DEVICES_GEN: AtomicU64 = AtomicU64::new(1);
/// Set once notifications are live; until then (or if they fail) readers
/// fall back to their old timed refresh.
static LIVE: AtomicBool = AtomicBool::new(false);
static TARGET: AtomicIsize = AtomicIsize::new(0);
static POSTED: AtomicBool = AtomicBool::new(false);

pub fn volume_gen() -> u64 {
    VOLUME_GEN.load(Ordering::Relaxed)
}
pub fn sessions_gen() -> u64 {
    SESSIONS_GEN.load(Ordering::Relaxed)
}
/// Counts volume and mute changes of apps, which leave the sessions as they are.
pub fn levels_gen() -> u64 {
    LEVELS_GEN.load(Ordering::Relaxed)
}
pub fn capture_gen() -> u64 {
    CAPTURE_GEN.load(Ordering::Relaxed)
}
pub fn devices_gen() -> u64 {
    DEVICES_GEN.load(Ordering::Relaxed)
}
/// True while change notifications work, so cached values can be trusted.
pub fn live() -> bool {
    LIVE.load(Ordering::Relaxed)
}

/// Beckon changed something itself: readers must look again.
pub fn bump_volume() {
    VOLUME_GEN.fetch_add(1, Ordering::Relaxed);
}

fn post() {
    // One message per burst: the main thread clears POSTED when it handles it.
    if POSTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let h = TARGET.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(h as *mut _)),
                WM_BECKON_AUDIO,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

// ---------- The callback objects ----------

#[implement(IMMNotificationClient)]
struct DeviceEvents;

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(
        &self,
        _id: &PCWSTR,
        _state: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        devices_changed();
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        devices_changed();
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        devices_changed();
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        devices_changed();
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _id: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        // Names and formats: nothing the bar shows depends on them.
        Ok(())
    }
}

fn devices_changed() {
    DEVICES_GEN.fetch_add(1, Ordering::Relaxed);
    VOLUME_GEN.fetch_add(1, Ordering::Relaxed);
    SESSIONS_GEN.fetch_add(1, Ordering::Relaxed);
    CAPTURE_GEN.fetch_add(1, Ordering::Relaxed);
    crate::privacy::wake();
    post();
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents;

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, _data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        VOLUME_GEN.fetch_add(1, Ordering::Relaxed);
        post();
        Ok(())
    }
}

/// New sessions on one device (`capture`: a recording device).
#[implement(IAudioSessionNotification)]
struct NewSessions {
    capture: bool,
}

impl IAudioSessionNotification_Impl for NewSessions_Impl {
    fn OnSessionCreated(&self, _s: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        session_changed(self.capture);
        Ok(())
    }
}

/// Changes of one session.
#[implement(IAudioSessionEvents)]
struct SessionEvents {
    capture: bool,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _n: &PCWSTR, _c: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _p: &PCWSTR, _c: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(
        &self,
        _v: f32,
        _m: BOOL,
        _c: *const GUID,
    ) -> windows::core::Result<()> {
        if self.capture {
            session_changed(true);
        } else {
            LEVELS_GEN.fetch_add(1, Ordering::Relaxed);
            post();
        }
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _n: u32,
        _a: *const f32,
        _ch: u32,
        _c: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(
        &self,
        _g: *const GUID,
        _c: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _s: AudioSessionState) -> windows::core::Result<()> {
        session_changed(self.capture);
        Ok(())
    }
    fn OnSessionDisconnected(&self, _r: AudioSessionDisconnectReason) -> windows::core::Result<()> {
        session_changed(self.capture);
        Ok(())
    }
}

fn session_changed(capture: bool) {
    if capture {
        CAPTURE_GEN.fetch_add(1, Ordering::Relaxed);
        crate::privacy::wake();
    } else {
        SESSIONS_GEN.fetch_add(1, Ordering::Relaxed);
    }
    post();
}

// ---------- Registrations (main thread) ----------

struct Watch {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    /// The default output and its volume callback.
    endpoint: Option<(IAudioEndpointVolume, IAudioEndpointVolumeCallback)>,
    managers: Vec<(IAudioSessionManager2, IAudioSessionNotification, bool)>,
    /// Each session, its callback and whether it records.
    sessions: Vec<(IAudioSessionControl, IAudioSessionEvents, bool)>,
    /// Generations the registrations were made for.
    devices_seen: u64,
    sessions_seen: (u64, u64),
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// The shared device enumerator of this thread (None before `start`).
pub fn enumerator() -> Option<IMMDeviceEnumerator> {
    WATCH.with(|w| w.borrow().as_ref().map(|w| w.enumerator.clone()))
}

/// The default output's volume control, kept registered for changes.
pub fn default_endpoint() -> Option<IAudioEndpointVolume> {
    WATCH.with(|w| {
        w.borrow()
            .as_ref()
            .and_then(|w| w.endpoint.as_ref().map(|(e, _)| e.clone()))
    })
}

/// Whether any playback session is muted, asked of the sessions watched here
/// already (no device is opened, no program looked up). None while nothing
/// is watched.
pub fn any_muted() -> Option<bool> {
    use windows::Win32::Media::Audio::{AudioSessionStateExpired, ISimpleAudioVolume};
    if !live() {
        return None;
    }
    // A session may have come since the last message.
    refresh();
    WATCH.with(|w| {
        let w = w.try_borrow().ok()?;
        Some(w.as_ref()?.sessions.iter().any(|(s, _, capture)| unsafe {
            !capture
                && s.cast::<ISimpleAudioVolume>()
                    .and_then(|v| v.GetMute())
                    .is_ok_and(|m| m.as_bool())
                && s.GetState().ok() != Some(AudioSessionStateExpired)
        }))
    })
}

/// Starts listening. `notify` (the main window) receives WM_BECKON_AUDIO.
pub fn start(notify: HWND) {
    TARGET.store(notify.0 as isize, Ordering::Relaxed);
    let ok = unsafe {
        (|| -> windows::core::Result<()> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IMMNotificationClient = DeviceEvents.into();
            enumerator.RegisterEndpointNotificationCallback(&client)?;
            WATCH.with(|w| {
                *w.borrow_mut() = Some(Watch {
                    enumerator,
                    client,
                    endpoint: None,
                    managers: Vec::new(),
                    sessions: Vec::new(),
                    devices_seen: 0,
                    sessions_seen: (0, 0),
                })
            });
            Ok(())
        })()
    };
    match ok {
        Ok(()) => {
            refresh();
            LIVE.store(true, Ordering::Relaxed);
            tracing::info!("audio change notifications on");
        }
        Err(e) => tracing::warn!("audio change notifications unavailable, polling instead: {e}"),
    }
}

pub fn stop() {
    LIVE.store(false, Ordering::Relaxed);
    if let Some(mut w) = WATCH.with(|w| w.borrow_mut().take()) {
        unregister_devices(&mut w);
        unsafe {
            let _ = w
                .enumerator
                .UnregisterEndpointNotificationCallback(&w.client);
        }
    }
}

/// Handles WM_BECKON_AUDIO: renews registrations if devices or sessions came
/// or went. Returns true when the caller should look at what changed.
pub fn on_message() -> bool {
    POSTED.store(false, Ordering::Release);
    let _probe = crate::stats::probe("audio change");
    refresh();
    true
}

fn refresh() {
    WATCH.with(|w| {
        let Ok(mut w) = w.try_borrow_mut() else {
            return; // under way further up the stack
        };
        let Some(w) = w.as_mut() else { return };
        let dev = devices_gen();
        if w.devices_seen != dev {
            w.devices_seen = dev;
            unregister_devices(w);
            register_devices(w);
            // The sessions belong to the devices: register them again too.
            w.sessions_seen = (0, 0);
        }
        let ses = (sessions_gen(), capture_gen());
        if w.sessions_seen != ses {
            w.sessions_seen = ses;
            register_sessions(w);
        }
    });
}

fn unregister_devices(w: &mut Watch) {
    unsafe {
        for (s, e, _) in w.sessions.drain(..) {
            let _ = s.UnregisterAudioSessionNotification(&e);
        }
        for (m, n, _) in w.managers.drain(..) {
            let _ = m.UnregisterSessionNotification(&n);
        }
        if let Some((ep, cb)) = w.endpoint.take() {
            let _ = ep.UnregisterControlChangeNotify(&cb);
        }
    }
}

fn register_devices(w: &mut Watch) {
    unsafe {
        if let Ok(dev) = w.enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            if let Ok(ep) = dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                let cb: IAudioEndpointVolumeCallback = VolumeEvents.into();
                if ep.RegisterControlChangeNotify(&cb).is_ok() {
                    w.endpoint = Some((ep, cb));
                }
            }
        }
        let Ok(coll) = w.enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE) else {
            return;
        };
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let capture = dev
                .cast::<windows::Win32::Media::Audio::IMMEndpoint>()
                .and_then(|e| e.GetDataFlow())
                .is_ok_and(|f| f == eCapture);
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let n: IAudioSessionNotification = NewSessions { capture }.into();
            if mgr.RegisterSessionNotification(&n).is_ok() {
                w.managers.push((mgr, n, capture));
            }
        }
    }
}

/// (Re-)registers for changes of every session. Sessions already watched
/// keep their registration; gone ones are dropped.
fn register_sessions(w: &mut Watch) {
    let mut keep: Vec<(IAudioSessionControl, IAudioSessionEvents, bool)> = Vec::new();
    let mut old = std::mem::take(&mut w.sessions);
    unsafe {
        for (mgr, _, capture) in &w.managers {
            let capture = *capture;
            // Also what makes Windows start sending OnSessionCreated.
            let Ok(list) = mgr.GetSessionEnumerator() else {
                continue;
            };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(ctl) = list.GetSession(i) else {
                    continue;
                };
                let raw = ctl.as_raw();
                if let Some(pos) = old.iter().position(|(c, ..)| c.as_raw() == raw) {
                    keep.push(old.swap_remove(pos));
                    continue;
                }
                let e: IAudioSessionEvents = SessionEvents { capture }.into();
                if ctl.RegisterAudioSessionNotification(&e).is_ok() {
                    keep.push((ctl, e, capture));
                }
            }
        }
        for (s, e, _) in old {
            let _ = s.UnregisterAudioSessionNotification(&e);
        }
    }
    w.sessions = keep;
}
