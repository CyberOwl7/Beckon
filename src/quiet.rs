//! Quiet while gaming: while a game (or other full-screen app) has the focus,
//! the background apps you list run in Windows' efficiency mode, the same as
//! Task Manager's leaf icon: EcoQoS (low CPU speed), a lower priority and a
//! low memory priority. They get their own settings back when the game ends.
//!
//! Beckon runs without admin rights, so apps running as admin are skipped
//! (and listed in Settings). The game itself, Beckon and Windows' own
//! processes are never touched.
//!
//! What each process had before is kept in `%LOCALAPPDATA%\Beckon\quiet.toml`
//! while it is quieted, so a Beckon crash or restart still puts it back.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetPriorityClass, GetProcessInformation, GetProcessTimes, OpenProcess, ProcessMemoryPriority,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, BELOW_NORMAL_PRIORITY_CLASS,
    IDLE_PRIORITY_CLASS, MEMORY_PRIORITY, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_INFORMATION, PROCESS_SET_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, KillTimer, SetTimer,
};

/// How often the list is re-checked while a game runs (new processes, focus).
const TICK_MS: u32 = 2000;
/// How long apps stay quiet after the game loses full screen (Alt+Tab, a
/// loading screen in a window), so short switches don't flip them back and forth.
const GRACE_MS: u128 = 15_000;

/// Program names that are never quieted, whatever the list says: Windows'
/// own processes (slowing them slows the game too) and Beckon.
const NEVER: &[&str] = &[
    "beckon.exe",
    "audiodg.exe",
    "csrss.exe",
    "conhost.exe",
    "ctfmon.exe",
    "dwm.exe",
    "explorer.exe",
    "fontdrvhost.exe",
    "lsass.exe",
    "registry",
    "searchhost.exe",
    "services.exe",
    "shellexperiencehost.exe",
    "sihost.exe",
    "smss.exe",
    "startmenuexperiencehost.exe",
    "svchost.exe",
    "system",
    "textinputhost.exe",
    "wininit.exe",
    "winlogon.exe",
];

/// True when `exe` (a file name) may go on the list.
pub fn allowed(exe: &str) -> bool {
    let e = exe.trim().to_lowercase();
    !e.is_empty() && e.ends_with(".exe") && !NEVER.contains(&e.as_str())
}

/// The list's form of a program: its file name in lower case.
pub fn key(path_or_name: &str) -> String {
    path_or_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(path_or_name)
        .trim()
        .to_lowercase()
}

/// What a process had before it was quieted.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    pid: u32,
    exe: String,
    /// Process creation time: a reused pid is a different process.
    created: u64,
    priority: u32,
    /// The power throttling control and state masks it had.
    throttle_control: u32,
    throttle_state: u32,
    memory_priority: u32,
    /// What we set, so a priority the app changed itself is left alone.
    set_priority: u32,
}

#[derive(Default, Serialize, Deserialize)]
struct SavedFile {
    #[serde(default)]
    process: Vec<Saved>,
}

#[derive(Default)]
struct State {
    enabled: bool,
    strong: bool,
    apps: Vec<String>,
    /// A game currently has the focus in full screen.
    game: bool,
    /// When the game last lost full screen (grace period running).
    lost_at: Option<Instant>,
    timer: usize,
    quieted: HashMap<u32, Saved>,
    /// Listed programs that run as admin, so they couldn't be changed.
    needs_admin: BTreeSet<String>,
    restored_leftovers: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn file() -> std::path::PathBuf {
    crate::paths::data_dir().join("quiet.toml")
}

/// Applies the settings. Called at start and after every config change.
pub fn set_options(enabled: bool, strong: bool, apps: &[String]) {
    let first = STATE.with(|s| !std::mem::replace(&mut s.borrow_mut().restored_leftovers, true));
    if first {
        restore_leftovers();
    }
    let apps: Vec<String> = apps.iter().map(|a| key(a)).filter(|a| allowed(a)).collect();
    let changed = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let changed = s.enabled != enabled || s.strong != strong || s.apps != apps;
        s.enabled = enabled;
        s.strong = strong;
        s.apps = apps;
        let s = &mut *s;
        s.needs_admin.retain(|e| s.apps.contains(e));
        changed
    });
    if changed {
        // Put everything back, then quiet the new list if a game is on.
        restore_all();
        if crate::gamemode::fullscreen_now() {
            fullscreen_changed(true);
        }
    }
}

/// Programs on the list that run as admin (Beckon can't change those).
pub fn needs_admin() -> Vec<String> {
    STATE.with(|s| s.borrow().needs_admin.iter().cloned().collect())
}

/// How many processes are quiet right now.
pub fn quieted_count() -> usize {
    STATE.with(|s| s.borrow().quieted.len())
}

/// Called when the focused window starts or stops being full screen.
pub fn fullscreen_changed(now: bool) {
    let active = STATE.with(|s| {
        let mut s = s.borrow_mut();
        if !s.enabled || s.apps.is_empty() {
            return false;
        }
        s.game = now;
        if now {
            s.lost_at = None;
        } else if !s.quieted.is_empty() && s.lost_at.is_none() {
            s.lost_at = Some(Instant::now());
        }
        now || !s.quieted.is_empty()
    });
    if active {
        start_timer();
        if now {
            scan();
        }
    }
}

/// Puts every quieted app back (Beckon is closing, paused, or the list changed).
pub fn restore_all() {
    stop_timer();
    let all: Vec<Saved> = STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.game = false;
        s.lost_at = None;
        s.quieted.drain().map(|(_, v)| v).collect()
    });
    for v in &all {
        restore(v);
    }
    save_file();
}

fn start_timer() {
    let running = STATE.with(|s| s.borrow().timer != 0);
    if !running {
        let id = unsafe { SetTimer(None, 0, TICK_MS, Some(on_timer)) };
        STATE.with(|s| s.borrow_mut().timer = id);
    }
}

fn stop_timer() {
    let id = STATE.with(|s| std::mem::take(&mut s.borrow_mut().timer));
    if id != 0 {
        unsafe {
            let _ = KillTimer(None, id);
        }
    }
}

unsafe extern "system" fn on_timer(_: HWND, _: u32, _: usize, _: u32) {
    let _probe = crate::stats::probe("quiet while gaming");
    let now = crate::gamemode::fullscreen_now();
    let (expired, idle) = STATE.with(|s| {
        let mut s = s.borrow_mut();
        if now {
            s.game = true;
            s.lost_at = None;
        } else if s.game || s.lost_at.is_none() {
            s.game = false;
            s.lost_at.get_or_insert_with(Instant::now);
        }
        let expired = s
            .lost_at
            .is_some_and(|t| t.elapsed().as_millis() >= GRACE_MS);
        (expired, !now && s.quieted.is_empty())
    });
    if expired || idle {
        restore_all();
    } else if now {
        scan();
    } else {
        // Grace period: still give back the app you switched to.
        release_foreground();
    }
}

/// The program that has the focus, and its pid.
fn foreground() -> Option<(u32, String)> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
    let exe = crate::icons::exe_path(fg).map(|p| key(&p))?;
    Some((pid, exe))
}

/// Gives back processes of the focused program: you're using it now (a
/// browser playing a full-screen video, or a chat app you switched to).
fn release_foreground() {
    let Some((_, exe)) = foreground() else {
        return;
    };
    let back: Vec<Saved> = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let pids: Vec<u32> = s
            .quieted
            .values()
            .filter(|v| v.exe == exe)
            .map(|v| v.pid)
            .collect();
        pids.iter().filter_map(|p| s.quieted.remove(p)).collect()
    });
    if !back.is_empty() {
        tracing::info!(app = %exe, n = back.len(), "quiet: in focus, restored");
        for v in &back {
            restore(v);
        }
        save_file();
    }
}

/// Quiets processes of listed programs that aren't quiet yet.
fn scan() {
    release_foreground();
    let (apps, strong, known) = STATE.with(|s| {
        let s = s.borrow();
        (
            s.apps.clone(),
            s.strong,
            s.quieted
                .keys()
                .copied()
                .collect::<std::collections::HashSet<u32>>(),
        )
    });
    if apps.is_empty() {
        return;
    }
    let fg = foreground();
    let me = std::process::id();
    let mut added = 0;
    let mut denied: BTreeSet<String> = BTreeSet::new();
    let mut seen_alive: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for (pid, exe) in processes() {
        seen_alive.insert(pid);
        if pid == me || known.contains(&pid) || !apps.contains(&exe) || !allowed(&exe) {
            continue;
        }
        // Never the game (or whatever is in focus) itself.
        if fg.as_ref().is_some_and(|(p, e)| *p == pid || *e == exe) {
            continue;
        }
        match quiet(pid, &exe, strong) {
            Ok(saved) => {
                STATE.with(|s| s.borrow_mut().quieted.insert(pid, saved));
                added += 1;
            }
            Err(Denied) => {
                denied.insert(exe);
            }
        }
    }
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        // Processes that ended: nothing to put back.
        s.quieted.retain(|p, _| seen_alive.contains(p));
        for d in denied {
            if s.needs_admin.insert(d.clone()) {
                tracing::info!(app = %d, "quiet: runs as admin, skipped");
            }
        }
    });
    if added > 0 {
        tracing::info!(added, total = quieted_count(), "quiet: apps quieted");
        save_file();
    }
}

/// Running processes as (pid, lower-case file name).
pub(crate) fn processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
                let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
                out.push((e.th32ProcessID, name));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

struct Denied;

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32) -> Option<Handle> {
    unsafe {
        OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION,
            false,
            pid,
        )
        .ok()
        .map(Handle)
    }
}

fn created(h: &Handle) -> u64 {
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        if GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u).is_err() {
            return 0;
        }
    }
    ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64
}

unsafe fn get_info<T: Default>(h: &Handle, class: PROCESS_INFORMATION_CLASS) -> Option<T> {
    let mut v = T::default();
    GetProcessInformation(
        h.0,
        class,
        &mut v as *mut T as *mut _,
        std::mem::size_of::<T>() as u32,
    )
    .ok()
    .map(|_| v)
}

unsafe fn set_info<T>(h: &Handle, class: PROCESS_INFORMATION_CLASS, v: &T) -> bool {
    SetProcessInformation(
        h.0,
        class,
        v as *const T as *const _,
        std::mem::size_of::<T>() as u32,
    )
    .is_ok()
}

fn throttle(control: u32, state: u32) -> PROCESS_POWER_THROTTLING_STATE {
    PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control,
        StateMask: state,
    }
}

/// Puts one process into efficiency mode; returns what it had before.
fn quiet(pid: u32, exe: &str, strong: bool) -> Result<Saved, Denied> {
    // Apps running as admin (or protected) can't be opened for this.
    let h = open(pid).ok_or(Denied)?;
    unsafe {
        let priority = GetPriorityClass(h.0);
        if priority == 0 {
            return Err(Denied);
        }
        let old_throttle: PROCESS_POWER_THROTTLING_STATE =
            get_info(&h, ProcessPowerThrottling).unwrap_or(throttle(0, 0));
        let old_mem: MEMORY_PRIORITY_INFORMATION =
            get_info(&h, ProcessMemoryPriority).unwrap_or(MEMORY_PRIORITY_INFORMATION {
                MemoryPriority: MEMORY_PRIORITY(5), // MEMORY_PRIORITY_NORMAL
            });
        let target = if strong {
            IDLE_PRIORITY_CLASS
        } else {
            BELOW_NORMAL_PRIORITY_CLASS
        };
        // Already lower (an app that runs at Idle by itself): keep it.
        let set_priority = if priority == IDLE_PRIORITY_CLASS.0 {
            priority
        } else {
            if SetPriorityClass(h.0, target).is_err() {
                return Err(Denied);
            }
            target.0
        };
        let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        let _ = set_info(&h, ProcessPowerThrottling, &throttle(speed, speed));
        let _ = set_info(
            &h,
            ProcessMemoryPriority,
            &MEMORY_PRIORITY_INFORMATION {
                MemoryPriority: MEMORY_PRIORITY_LOW,
            },
        );
        Ok(Saved {
            pid,
            exe: exe.to_string(),
            created: created(&h),
            priority,
            throttle_control: old_throttle.ControlMask,
            throttle_state: old_throttle.StateMask,
            memory_priority: old_mem.MemoryPriority.0,
            set_priority,
        })
    }
}

/// Gives a process back what it had.
fn restore(v: &Saved) {
    let Some(h) = open(v.pid) else {
        return; // gone, or no longer ours
    };
    if v.created != 0 && created(&h) != v.created {
        return; // the pid now belongs to another process
    }
    unsafe {
        if GetPriorityClass(h.0) == v.set_priority && v.priority != v.set_priority {
            let _ = SetPriorityClass(h.0, PROCESS_CREATION_FLAGS(v.priority));
        }
        let _ = set_info(
            &h,
            ProcessPowerThrottling,
            &throttle(v.throttle_control, v.throttle_state),
        );
        let _ = set_info(
            &h,
            ProcessMemoryPriority,
            &MEMORY_PRIORITY_INFORMATION {
                MemoryPriority: MEMORY_PRIORITY(v.memory_priority),
            },
        );
    }
}

fn save_file() {
    let list: Vec<Saved> = STATE.with(|s| s.borrow().quieted.values().cloned().collect());
    if list.is_empty() {
        let _ = std::fs::remove_file(file());
        return;
    }
    let text = toml::to_string(&SavedFile { process: list }).unwrap_or_default();
    if let Err(e) = crate::util::write_atomic(&file(), text) {
        tracing::error!("quiet.toml not saved: {e}");
    }
}

/// After a crash or restart: puts back apps a previous run left quiet.
fn restore_leftovers() {
    let Ok(text) = std::fs::read_to_string(file()) else {
        return;
    };
    let list = toml::from_str::<SavedFile>(&text)
        .map(|f| f.process)
        .unwrap_or_default();
    tracing::info!(
        n = list.len(),
        "quiet: restoring apps left quiet by the last run"
    );
    for v in &list {
        restore(v);
    }
    let _ = std::fs::remove_file(file());
}
