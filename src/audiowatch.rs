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
//!
//! Windows doesn't say whether an open sound stream is silent, so while any
//! app has one open its level is read once a second, to know which apps made
//! a sound lately (`heard`). With no stream open that timer is off.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
    IAudioMeterInformation,
};
use windows::Win32::Media::Audio::{
    eAll, eCapture, eConsole, eRender, AudioSessionDisconnectReason, AudioSessionState,
    AudioSessionStateActive, AudioSessionStateExpired, EDataFlow, ERole, IAudioSessionControl,
    IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume, MMDeviceEnumerator,
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetCoalescableTimer, WM_APP};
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
        crate::util::post(crate::util::isize_to_hwnd(h), WM_BECKON_AUDIO, 0, 0);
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
    /// Set when the session starts a stream, for sounds that are over before
    /// their level can be read.
    started: Arc<AtomicBool>,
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
    fn OnStateChanged(&self, s: AudioSessionState) -> windows::core::Result<()> {
        if s == AudioSessionStateActive {
            self.started.store(true, Ordering::Relaxed);
        }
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

/// One audio session, watched for changes.
struct Session {
    /// Windows' name for it, empty if it doesn't say.
    id: String,
    ctl: IAudioSessionControl,
    events: IAudioSessionEvents,
    /// It records.
    capture: bool,
    /// Windows' own sounds.
    system: bool,
    pid: u32,
    /// The id of the device it is on.
    device: Rc<str>,
    meter: Option<IAudioMeterInformation>,
    /// Shared with `events`.
    started: Arc<AtomicBool>,
}

impl Session {
    fn expired(&self) -> bool {
        unsafe { self.ctl.GetState() }.ok() == Some(AudioSessionStateExpired)
    }

    fn muted(&self) -> bool {
        unsafe {
            self.ctl
                .cast::<ISimpleAudioVolume>()
                .and_then(|v| v.GetMute())
                .is_ok_and(|m| m.as_bool())
        }
    }

    /// Whether `ctl`, named `id`, is this session. Windows may hand out
    /// another object for it each time it is asked.
    fn is(&self, ctl: &IAudioSessionControl, id: &str) -> bool {
        self.ctl.as_raw() == ctl.as_raw() || !id.is_empty() && self.id == id && !self.expired()
    }
}

/// A device's sessions: their callback, whether it records, and its id.
type Manager = (
    IAudioSessionManager2,
    IAudioSessionNotification,
    bool,
    Rc<str>,
);

struct Watch {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    /// The default output and its volume callback.
    endpoint: Option<(IAudioEndpointVolume, IAudioEndpointVolumeCallback)>,
    managers: Vec<Manager>,
    sessions: Vec<Session>,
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

/// The muted apps' keys (see `audio::App::key`), asked of the sessions watched
/// here already: no device is opened, which costs milliseconds and, done at
/// every change of a day, made Windows' audio library take ever more memory.
/// An app's first session on a device speaks for all of them there. None while
/// nothing is watched.
pub fn muted_apps() -> Option<Vec<String>> {
    if !live() {
        return None;
    }
    // A session may have come since the last message.
    refresh();
    WATCH.with(|w| {
        let w = w.try_borrow().ok()?;
        let apps: Vec<(&str, u32, bool)> = w
            .as_ref()?
            .sessions
            .iter()
            .filter(|s| !s.capture && !s.system && !s.expired())
            .map(|s| (&*s.device, s.pid, s.muted()))
            .collect();
        // Mostly no app is muted. Only then are the programs looked up.
        if !apps.iter().any(|(.., muted)| *muted) {
            return Some(Vec::new());
        }
        let key = |pid| crate::util::exe_of_pid(pid).map(|e| e.to_lowercase());
        Some(muted_keys(apps.into_iter().filter_map(
            |(device, pid, muted)| Some((device, key(pid)?, muted)),
        )))
    })
}

/// The keys of the apps whose first session on some device is muted.
fn muted_keys<'a>(sessions: impl Iterator<Item = (&'a str, String, bool)>) -> Vec<String> {
    let mut seen: Vec<(&str, String)> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for (device, key, muted) in sessions {
        if seen.iter().any(|(d, k)| *d == device && *k == key) {
            continue;
        }
        if muted && !out.contains(&key) {
            out.push(key.clone());
        }
        seen.push((device, key));
    }
    out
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
            listen();
            tracing::info!("audio change notifications on");
        }
        Err(e) => tracing::warn!("audio change notifications unavailable, polling instead: {e}"),
    }
}

pub fn stop() {
    LIVE.store(false, Ordering::Relaxed);
    listen_timer(false);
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
/// or went.
pub fn on_message() {
    POSTED.store(false, Ordering::Release);
    let _probe = crate::stats::probe("audio change");
    refresh();
    listen();
}

// ---------- Which apps made a sound lately ----------

/// The main window's timer that reads the levels of open streams.
pub const TIMER_LISTEN: usize = 23;
const LISTEN_MS: u32 = 1000;
/// An app that made no sound for this long is inactive.
const QUIET: Duration = Duration::from_secs(30);
/// Levels up to this are silence (-80 dB: noise added by some players).
const SILENCE: f32 = 0.0001;

/// When each process was last heard on each device, the last `QUIET` only.
#[derive(Default)]
struct Heard(Vec<(Rc<str>, u32, Instant)>);

impl Heard {
    fn note(&mut self, device: &Rc<str>, pid: u32, now: Instant) {
        self.0.retain(|(d, p, at)| {
            now.saturating_duration_since(*at) < QUIET && !(*p == pid && d == device)
        });
        self.0.push((device.clone(), pid, now));
    }

    fn lately(&self, device: &str, pids: &[u32], now: Instant) -> bool {
        self.0.iter().any(|(d, p, at)| {
            &**d == device && pids.contains(p) && now.saturating_duration_since(*at) < QUIET
        })
    }
}

thread_local! {
    static HEARD: RefCell<Heard> = RefCell::default();
    static LISTENING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether one of these processes made a sound on `device` in the last 30
/// seconds. None when that isn't known (no change notifications).
pub fn heard(device: &str, pids: &[u32]) -> Option<bool> {
    live().then(|| HEARD.with(|h| h.borrow().lately(device, pids, Instant::now())))
}

/// These processes play at level `peak` on `device` right now.
pub fn note_level(device: &Rc<str>, pids: &[u32], peak: f32) {
    if peak > SILENCE {
        let now = Instant::now();
        HEARD.with(|h| {
            let mut h = h.borrow_mut();
            for pid in pids {
                h.note(device, *pid, now);
            }
        });
    }
}

/// Reads the level of every open stream, and keeps the timer going only
/// while there is one.
pub fn listen() {
    let _probe = crate::stats::probe("audio levels");
    let open = WATCH.with(|w| {
        let Ok(w) = w.try_borrow() else {
            return None; // under way further up the stack
        };
        let mut open = false;
        for s in w.iter().flat_map(|w| &w.sessions).filter(|s| !s.capture) {
            // A stream that just started counts as heard: a short sound may
            // be over already.
            let mut peak = if s.started.swap(false, Ordering::Relaxed) {
                1.0
            } else {
                0.0
            };
            unsafe {
                if s.ctl.GetState().ok() == Some(AudioSessionStateActive) {
                    open = true;
                    if let Some(p) = s.meter.as_ref().and_then(|m| m.GetPeakValue().ok()) {
                        peak = p.max(peak);
                    }
                }
            }
            note_level(&s.device, &[s.pid], peak);
        }
        Some(open)
    });
    if let Some(open) = open {
        listen_timer(open);
    }
}

fn listen_timer(on: bool) {
    if LISTENING.with(|l| l.replace(on)) == on {
        return;
    }
    let hwnd = Some(HWND(TARGET.load(Ordering::Relaxed) as *mut _));
    unsafe {
        if on {
            SetCoalescableTimer(hwnd, TIMER_LISTEN, LISTEN_MS, None, 200);
        } else {
            let _ = KillTimer(hwnd, TIMER_LISTEN);
        }
    }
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
            // Only a session that came since the last look can have started
            // just now: the first look finds streams that were open before.
            let first = std::mem::replace(&mut w.sessions_seen, ses) == (0, 0);
            register_sessions(w, first);
        }
    });
}

fn unregister_devices(w: &mut Watch) {
    unsafe {
        for s in w.sessions.drain(..) {
            let _ = s.ctl.UnregisterAudioSessionNotification(&s.events);
        }
        for (m, n, ..) in w.managers.drain(..) {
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
            let id = crate::audio::device_id(&dev).unwrap_or_default().into();
            let n: IAudioSessionNotification = NewSessions { capture }.into();
            if mgr.RegisterSessionNotification(&n).is_ok() {
                w.managers.push((mgr, n, capture, id));
            }
        }
    }
}

/// (Re-)registers for changes of every session. Sessions already watched
/// keep their registration; gone ones are dropped.
fn register_sessions(w: &mut Watch, first: bool) {
    let mut keep: Vec<Session> = Vec::new();
    let mut old = std::mem::take(&mut w.sessions);
    // By process, not by object: Windows may hand out another object for a
    // session that was here before.
    let known: Vec<(Rc<str>, u32)> = old.iter().map(|s| (s.device.clone(), s.pid)).collect();
    unsafe {
        for (mgr, _, capture, device) in &w.managers {
            let capture = *capture;
            // Also what makes Windows start sending OnSessionCreated.
            let Ok(list) = mgr.GetSessionEnumerator() else {
                continue;
            };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(ctl) = list.GetSession(i) else {
                    continue;
                };
                let more = ctl.cast::<IAudioSessionControl2>().ok();
                let id = more
                    .as_ref()
                    .and_then(|c| c.GetSessionInstanceIdentifier().ok())
                    .and_then(crate::util::take_pwstr)
                    .unwrap_or_default();
                if let Some(pos) = old.iter().position(|s| s.is(&ctl, &id)) {
                    keep.push(old.swap_remove(pos));
                    continue;
                }
                let started = Arc::new(AtomicBool::new(false));
                let events: IAudioSessionEvents = SessionEvents {
                    capture,
                    started: started.clone(),
                }
                .into();
                if ctl.RegisterAudioSessionNotification(&events).is_ok() {
                    let pid = more
                        .as_ref()
                        .and_then(|c| c.GetProcessId().ok())
                        .unwrap_or(0);
                    let new = !first && !known.iter().any(|(d, p)| d == device && *p == pid);
                    if new && ctl.GetState().ok() == Some(AudioSessionStateActive) {
                        started.store(true, Ordering::Relaxed);
                    }
                    keep.push(Session {
                        id,
                        system: more.is_some_and(|c| c.IsSystemSoundsSession() == S_OK),
                        pid,
                        meter: ctl.cast().ok(),
                        ctl,
                        events,
                        capture,
                        device: device.clone(),
                        started,
                    });
                }
            }
        }
        for s in old {
            if !s.capture && s.started.load(Ordering::Relaxed) {
                note_level(&s.device, &[s.pid], 1.0);
            }
            let _ = s.ctl.UnregisterAudioSessionNotification(&s.events);
        }
    }
    w.sessions = keep;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_session_on_a_device_tells_if_an_app_is_muted() {
        let keys = |list: &[(&'static str, &str, bool)]| {
            muted_keys(list.iter().map(|(d, k, m)| (*d, k.to_string(), *m)))
        };
        assert!(keys(&[]).is_empty());
        assert!(keys(&[("a", "x", false), ("a", "x", true)]).is_empty());
        assert_eq!(keys(&[("a", "x", true), ("a", "x", false)]), ["x"]);
        // Muted on one of two devices, and once in the list.
        assert_eq!(keys(&[("a", "x", false), ("b", "x", true)]), ["x"]);
        assert_eq!(keys(&[("a", "x", true), ("b", "x", true)]), ["x"]);
    }

    #[test]
    fn heard_for_thirty_seconds_per_device() {
        let (a, b): (Rc<str>, Rc<str>) = ("speakers".into(), "headphones".into());
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut h = Heard::default();
        assert!(!h.lately(&a, &[1], t));
        h.note(&a, 1, t);
        assert!(h.lately(&a, &[7, 1], at(29)));
        assert!(!h.lately(&a, &[1], at(30)));
        assert!(!h.lately(&b, &[1], t));
        assert!(!h.lately(&a, &[2], t));
        // Heard again: the 30 seconds start over, in one entry.
        h.note(&a, 1, at(20));
        assert_eq!(h.0.len(), 1);
        assert!(h.lately(&a, &[1], at(49)));
        // Old entries go when something else is heard.
        h.note(&b, 2, at(60));
        assert_eq!(h.0.len(), 1);
    }
}
