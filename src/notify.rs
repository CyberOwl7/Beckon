//! Reading Windows notifications for Beckon's notification panel.
//!
//! Windows only lets an app read notifications when the app has package
//! identity. Beckon gets that from a sparse package registered by
//! packaging\register.ps1. Without it, the bell opens the Windows panel.

use std::sync::Mutex;
use std::time::Instant;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

pub const WM_BECKON_NOTES: u32 = WM_APP + 11;

#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub id: u32,
    pub app: String,
    /// The sending app's AppUserModelID (may be empty), to bring it up.
    pub app_id: String,
    pub title: String,
    pub body: String,
    /// 100 ns ticks since 1601 (UTC).
    pub time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    NoIdentity,
    Allowed,
    Denied,
    NotAsked,
}

static NOTES: Mutex<Option<Vec<Note>>> = Mutex::new(None);

/// True when Beckon runs with package identity (the sparse package is registered).
pub fn has_identity() -> bool {
    let mut len = 0u32;
    let r = unsafe {
        windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName(&mut len, None)
    };
    // ERROR_INSUFFICIENT_BUFFER means there is a package name to return.
    r.0 == 122
}

/// Last access answer and when it was read: asked often (every
/// notification check), it changes only through Windows' settings.
static ACCESS: Mutex<Option<(std::time::Instant, Access)>> = Mutex::new(None);

pub fn access() -> Access {
    if let Some((t, a)) = *ACCESS.lock().unwrap_or_else(|e| e.into_inner()) {
        if t.elapsed() < std::time::Duration::from_secs(30) {
            return a;
        }
    }
    let a = read_access();
    *ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), a));
    a
}

fn forget_access() {
    *ACCESS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn read_access() -> Access {
    if !has_identity() {
        return Access::NoIdentity;
    }
    let status = UserNotificationListener::Current().and_then(|l| l.GetAccessStatus());
    match status {
        Ok(UserNotificationListenerAccessStatus::Allowed) => Access::Allowed,
        Ok(UserNotificationListenerAccessStatus::Denied) => Access::Denied,
        Ok(_) => Access::NotAsked,
        Err(e) => {
            tracing::warn!("notification access check failed: {e}");
            Access::Denied
        }
    }
}

/// Shows Windows' consent prompt. `notify` gets WM_BECKON_NOTES when answered.
pub fn request_access(notify: HWND) {
    forget_access();
    let target = notify.0 as isize;
    let r = (|| -> windows::core::Result<()> {
        let op = UserNotificationListener::Current()?.RequestAccessAsync()?;
        op.SetCompleted(&windows_future::AsyncOperationCompletedHandler::new(
            move |_, _| {
                forget_access();
                crate::util::post(crate::util::isize_to_hwnd(target), WM_BECKON_NOTES, 0, 0);
                Ok(())
            },
        ))
    })();
    if let Err(e) = r {
        tracing::error!("notification access request failed: {e}");
    }
}

/// Reads the current notifications on the worker thread; `notify` gets
/// WM_BECKON_NOTES with the list.
pub fn fetch(notify: HWND) {
    send(notify, Why::Wanted);
}

/// Like `fetch`, but `notify` hears back only if the list changed since the
/// last read (the shell-mode pop-up check).
pub fn check(notify: HWND) {
    send(notify, Why::Timer);
}

/// True once Windows reports changes itself (NotificationChanged): then the
/// timed check is not needed.
pub fn events_live() -> bool {
    EVENTS_LIVE.load(std::sync::atomic::Ordering::Relaxed)
}

static EVENTS_LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads that failed in a row (0 once one works).
static FAILS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// How long the timed check should wait before its next read, in ms: every
/// 3 s while reading works; after five failures in a row every 30 s, after
/// twenty every 5 minutes. A read that keeps failing (the notification
/// service is not there for a shell other than Explorer) used to be
/// retried every 3 s all day.
///
/// `quiet`: nothing found now would pop up (do not disturb, a full-screen
/// app). Then every 30 s is enough for the bell's count. Most of these checks
/// only look at whether anything changed (see `notestore`).
pub fn check_gap_ms(quiet: bool) -> u32 {
    gap_ms(FAILS.load(std::sync::atomic::Ordering::Relaxed), quiet)
}

fn gap_ms(fails: u32, quiet: bool) -> u32 {
    match fails {
        0..=4 if quiet => 30_000,
        0..=4 => 3000,
        5..=19 => 30_000,
        _ => 300_000,
    }
}

struct Req {
    target: isize,
    why: Why,
}

/// Why the list is asked for; the later ones matter more.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Why {
    /// On a timer: read only if something may have changed.
    Timer,
    /// Windows says that something changed.
    Changed,
    /// Post the list even when nothing changed.
    Wanted,
}

static WORKER: Mutex<Option<std::sync::mpsc::Sender<Req>>> = Mutex::new(None);

fn send(notify: HWND, why: Why) {
    let target = notify.0 as isize;
    let mut w = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = w.as_ref() {
        if tx.send(Req { target, why }).is_ok() {
            return;
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<Req>();
    let spawned = std::thread::Builder::new()
        .name("notifications".into())
        .spawn(move || worker(rx));
    if spawned.is_ok() {
        let _ = tx.send(Req { target, why });
        *w = Some(tx);
    }
}

/// One long-lived thread with one listener: reads the list when asked, and
/// re-reads a notification's text only the first time it is seen.
fn worker(rx: std::sync::mpsc::Receiver<Req>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut reader = Reader::default();
    // Windows' own change event, if it lets a desktop app have it. Asked for
    // once at most, and never as the shell: the logs of a real PC show
    // Windows' notification service going down at nearly every request there
    // ("the remote procedure call failed", then reads that fail until it is
    // back up). Asked again every 10 minutes, it went down for good after a
    // few hours, and with it the notifications of every app.
    let mut ask = !crate::shell::active();
    // The read can fail every 3 s for hours (shell mode without the
    // notification service): log a failure once, until it changes or works.
    let mut failing: Option<(String, usize)> = None;
    let mut store = crate::notestore::Watch::default();
    while let Ok(first) = rx.recv() {
        if std::mem::take(&mut ask) && !reader.subscribe(first.target) {
            // The listener may be broken now.
            reader.listener = None;
        }
        // Requests that piled up while reading count as one.
        let mut target = first.target;
        let mut why = first.why;
        while let Ok(r) = rx.try_recv() {
            target = r.target;
            if r.why > why {
                why = r.why;
            }
        }
        let force = why == Why::Wanted;
        let counters = crate::notestore::counters();
        let due = store.due(Instant::now(), counters);
        if why == Why::Timer && !due && failing.is_none() {
            continue;
        }
        let probe = crate::stats::probe("notifications read");
        let read = reader.read();
        drop(probe);
        if read.is_ok() {
            store.read(Instant::now(), counters, reader.new);
        }
        match read {
            Ok((notes, changed)) => {
                FAILS.store(0, std::sync::atomic::Ordering::Relaxed);
                if let Some((e, n)) = failing.take() {
                    tracing::info!("reading notifications works again (failed {n} times: {e})");
                }
                if !(changed || force) {
                    continue;
                }
                *NOTES.lock().unwrap_or_else(|e| e.into_inner()) = Some(notes);
            }
            Err(e) => {
                let n = FAILS.load(std::sync::atomic::Ordering::Relaxed);
                FAILS.store(n.saturating_add(1), std::sync::atomic::Ordering::Relaxed);
                let msg = e.to_string();
                match &mut failing {
                    Some((last, n)) if *last == msg => *n += 1,
                    _ => {
                        tracing::warn!("reading notifications failed: {msg} (repeats not logged)");
                        failing = Some((msg, 1));
                    }
                }
                if !force {
                    continue;
                }
            }
        }
        crate::util::post(crate::util::isize_to_hwnd(target), WM_BECKON_NOTES, 0, 0);
    }
}

#[derive(Default)]
struct Reader {
    listener: Option<UserNotificationListener>,
    /// Notes already read, by id.
    known: std::collections::HashMap<u32, Note>,
    /// App names by app id.
    apps: std::collections::HashMap<String, String>,
    /// The ids of the last list, in order.
    last_ids: Vec<u32>,
    /// The last list has one that the list before hadn't.
    new: bool,
}

impl Reader {
    fn listener(&mut self) -> windows::core::Result<UserNotificationListener> {
        if let Some(l) = &self.listener {
            return Ok(l.clone());
        }
        let l = UserNotificationListener::Current()?;
        self.listener = Some(l.clone());
        Ok(l)
    }

    /// Asks Windows for change events. Desktop apps are often refused; then
    /// the timer keeps checking. False if refused.
    /// Only once an event has really arrived does the timer stop (a refused
    /// subscription can also look like a silent one).
    fn subscribe(&mut self, target: isize) -> bool {
        let Ok(l) = self.listener() else {
            return false;
        };
        let handler = windows::Foundation::TypedEventHandler::new(move |_, _| {
            if !EVENTS_LIVE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::info!("notification change events arrive; timed check off");
            }
            // Changes come in bursts; the worker folds queued requests.
            send(HWND(target as *mut _), Why::Changed);
            Ok(())
        });
        match l.NotificationChanged(&handler) {
            Ok(_) => {
                tracing::info!("notification change events subscribed");
                true
            }
            Err(e) => {
                tracing::info!("notification change events unavailable ({e}); checking on a timer");
                false
            }
        }
    }

    /// The current list, and whether it differs from the last one.
    fn read(&mut self) -> windows::core::Result<(Vec<Note>, bool)> {
        self.new = false;
        let listener = self.listener()?;
        if listener.GetAccessStatus()? != UserNotificationListenerAccessStatus::Allowed {
            let changed = !self.last_ids.is_empty();
            self.last_ids.clear();
            self.known.clear();
            return Ok((Vec::new(), changed));
        }
        let list = listener
            .GetNotificationsAsync(NotificationKinds::Toast)?
            .join()?;
        let mut ids = Vec::new();
        let mut items = Vec::new();
        for i in 0..list.Size()? {
            let n = list.GetAt(i)?;
            let id = n.Id()?;
            ids.push(id);
            items.push((id, n));
        }
        let changed = ids != self.last_ids;
        self.new = ids.iter().any(|id| !self.last_ids.contains(id));
        if !changed {
            let notes = ids
                .iter()
                .filter_map(|id| self.known.get(id).cloned())
                .collect();
            return Ok((sorted(notes), false));
        }
        let generic = KnownNotificationBindings::ToastGeneric()?;
        let mut out = Vec::new();
        for (id, n) in items {
            if let Some(k) = self.known.get(&id) {
                out.push(k.clone());
                continue;
            }
            let note = self.note(id, &n, &generic);
            self.known.insert(id, note.clone());
            out.push(note);
        }
        self.known.retain(|id, _| ids.contains(id));
        self.last_ids = ids;
        Ok((sorted(out), true))
    }

    fn note(
        &mut self,
        id: u32,
        n: &windows::UI::Notifications::UserNotification,
        generic: &windows::core::HSTRING,
    ) -> Note {
        let info = n.AppInfo().ok();
        let app_id = info
            .as_ref()
            .and_then(|a| a.AppUserModelId().ok())
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();
        let app = match self.apps.get(&app_id) {
            Some(name) if !app_id.is_empty() => name.clone(),
            _ => {
                let name = info
                    .as_ref()
                    .and_then(|a| a.DisplayInfo().ok())
                    .and_then(|d| d.DisplayName().ok())
                    .map_or_else(|| "App".into(), |s| s.to_string_lossy());
                if !app_id.is_empty() {
                    self.apps.insert(app_id.clone(), name.clone());
                }
                name
            }
        };
        let mut texts: Vec<String> = Vec::new();
        if let Ok(binding) = n
            .Notification()
            .and_then(|x| x.Visual())
            .and_then(|v| v.GetBinding(generic))
        {
            if let Ok(elems) = binding.GetTextElements() {
                for j in 0..elems.Size().unwrap_or(0) {
                    if let Ok(t) = elems.GetAt(j).and_then(|e| e.Text()) {
                        let t = t.to_string_lossy();
                        if !t.trim().is_empty() {
                            texts.push(t);
                        }
                    }
                }
            }
        }
        let title = texts.first().cloned().unwrap_or_default();
        let body = texts
            .iter()
            .skip(1)
            .cloned()
            .collect::<Vec<_>>()
            .join(" · ");
        Note {
            id,
            app,
            app_id,
            title,
            body,
            time: n.CreationTime().map_or(0, |t| t.universal_time),
        }
    }
}

fn sorted(mut v: Vec<Note>) -> Vec<Note> {
    v.sort_by_key(|n| std::cmp::Reverse(n.time));
    v
}

/// The newest result of `fetch`, if one arrived since the last call.
pub fn take() -> Option<Vec<Note>> {
    NOTES.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Dismisses some notifications, then refreshes.
pub fn remove(notify: HWND, ids: Vec<u32>) {
    on_listener(notify, move |l| {
        for id in ids {
            let _ = l.RemoveNotification(id);
        }
    });
}

pub fn clear(notify: HWND) {
    on_listener(notify, |l| {
        let _ = l.ClearNotifications();
    });
}

/// Runs `f` on a worker thread, then refreshes.
fn on_listener(notify: HWND, f: impl FnOnce(&UserNotificationListener) + Send + 'static) {
    let target = notify.0 as isize;
    let _ = crate::util::spawn_com("notifications", move || {
        if let Ok(l) = UserNotificationListener::Current() {
            f(&l);
        }
        fetch(HWND(target as *mut _));
    });
}

/// "5 min", "2 h", "Yesterday" style age.
pub fn age(time: i64) -> String {
    let now = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
    let now = ((now.dwHighDateTime as i64) << 32) | now.dwLowDateTime as i64;
    let mins = (now - time).max(0) / 600_000_000;
    match mins {
        0 => "Now".into(),
        1..=59 => format!("{mins} min"),
        60..=1439 => format!("{} h", mins / 60),
        1440..=2879 => "Yesterday".into(),
        _ => format!("{} days", mins / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::gap_ms;

    #[test]
    fn checks_less_often_when_quiet_or_failing() {
        assert_eq!(gap_ms(0, false), 3000);
        assert_eq!(gap_ms(0, true), 30_000);
        assert_eq!(gap_ms(5, false), 30_000);
        assert_eq!(gap_ms(20, true), 300_000);
    }
}
