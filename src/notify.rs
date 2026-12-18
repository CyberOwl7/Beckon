//! Reading Windows notifications for Beckon's notification panel.
//!
//! Windows only lets an app read notifications when the app has package
//! identity. Beckon gets that from a sparse package registered by
//! packaging\register.ps1. Without it, the bell opens the Windows panel.

use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

pub const WM_BECKON_NOTES: u32 = WM_APP + 11;

#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub id: u32,
    pub app: String,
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

pub fn access() -> Access {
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
    let target = notify.0 as isize;
    let r = (|| -> windows::core::Result<()> {
        let op = UserNotificationListener::Current()?.RequestAccessAsync()?;
        op.SetCompleted(&windows_future::AsyncOperationCompletedHandler::new(
            move |_, _| {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(target as *mut _)),
                        WM_BECKON_NOTES,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                Ok(())
            },
        ))
    })();
    if let Err(e) = r {
        tracing::error!("notification access request failed: {e}");
    }
}

/// Reads the current notifications on a worker thread; `notify` gets WM_BECKON_NOTES.
pub fn fetch(notify: HWND) {
    let target = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("notifications".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let probe = crate::stats::probe("notifications read");
            let read = read_all();
            drop(probe);
            match read {
                Ok(notes) => *NOTES.lock().unwrap_or_else(|e| e.into_inner()) = Some(notes),
                Err(e) => tracing::warn!("reading notifications failed: {e}"),
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(target as *mut _)),
                    WM_BECKON_NOTES,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
}

/// The newest result of `fetch`, if one arrived since the last call.
pub fn take() -> Option<Vec<Note>> {
    NOTES.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn read_all() -> windows::core::Result<Vec<Note>> {
    let listener = UserNotificationListener::Current()?;
    if listener.GetAccessStatus()? != UserNotificationListenerAccessStatus::Allowed {
        return Ok(Vec::new());
    }
    let list = listener
        .GetNotificationsAsync(NotificationKinds::Toast)?
        .join()?;
    let generic = KnownNotificationBindings::ToastGeneric()?;
    let mut out = Vec::new();
    for i in 0..list.Size()? {
        let n = list.GetAt(i)?;
        let app = n
            .AppInfo()
            .and_then(|a| a.DisplayInfo())
            .and_then(|d| d.DisplayName())
            .map(|s| s.to_string_lossy())
            .unwrap_or_else(|_| "App".into());
        let mut texts: Vec<String> = Vec::new();
        if let Ok(binding) = n
            .Notification()
            .and_then(|x| x.Visual())
            .and_then(|v| v.GetBinding(&generic))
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
        out.push(Note {
            id: n.Id()?,
            app,
            title,
            body,
            time: n.CreationTime().map(|t| t.universal_time).unwrap_or(0),
        });
    }
    out.sort_by_key(|n| std::cmp::Reverse(n.time));
    Ok(out)
}

/// Dismisses one notification (on a worker thread), then refreshes.
pub fn remove(notify: HWND, ids: Vec<u32>) {
    let target = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("notifications".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Ok(l) = UserNotificationListener::Current() {
                for id in ids {
                    let _ = l.RemoveNotification(id);
                }
            }
            fetch(HWND(target as *mut _));
        });
}

pub fn clear(notify: HWND) {
    let target = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("notifications".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Ok(l) = UserNotificationListener::Current() {
                let _ = l.ClearNotifications();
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
