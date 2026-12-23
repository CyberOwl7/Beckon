//! Startup timing and memory use, for the log and the "Copy report" button
//! on Settings > About. Startup phases are logged as they finish; memory is
//! logged a minute after start and then every 30 minutes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetGuiResources, GR_GDIOBJECTS, GR_USEROBJECTS,
};

static START: OnceLock<Instant> = OnceLock::new();
static PHASES: Mutex<Vec<(&'static str, u128)>> = Mutex::new(Vec::new());

/// Call first thing in main.
pub fn begin() {
    let _ = START.set(Instant::now());
}

fn elapsed_ms() -> u128 {
    START.get().map_or(0, |s| s.elapsed().as_millis())
}

/// A startup phase finished.
pub fn mark(phase: &'static str) {
    let ms = elapsed_ms();
    tracing::info!("startup: {phase} at {ms} ms");
    if let Ok(mut p) = PHASES.lock() {
        p.push((phase, ms));
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Memory {
    pub working_mb: f64,
    pub peak_working_mb: f64,
    pub private_mb: f64,
    pub gdi: u32,
    pub user: u32,
}

pub fn memory() -> Memory {
    unsafe {
        let proc = GetCurrentProcess();
        let mut m = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
        let ok = GetProcessMemoryInfo(proc, &mut m as *mut _ as *mut PROCESS_MEMORY_COUNTERS, m.cb)
            .is_ok();
        Memory {
            working_mb: if ok { mb(m.WorkingSetSize) } else { 0.0 },
            peak_working_mb: if ok { mb(m.PeakWorkingSetSize) } else { 0.0 },
            private_mb: if ok { mb(m.PrivateUsage) } else { 0.0 },
            gdi: GetGuiResources(proc, GR_GDIOBJECTS),
            user: GetGuiResources(proc, GR_USEROBJECTS),
        }
    }
}

/// Logs memory use (from the main window's timer).
pub fn log_memory() {
    let m = memory();
    tracing::info!(
        "memory: working set {:.1} MB (peak {:.1}), private {:.1} MB, {} GDI / {} USER objects, {} window snapshots ({} KB), up {} min",
        m.working_mb,
        m.peak_working_mb,
        m.private_mb,
        m.gdi,
        m.user,
        crate::snapshot::count().0,
        crate::snapshot::count().1,
        elapsed_ms() / 60_000
    );
    tracing::info!("cpu counters:\n{}\n{}", counters(), threads());
}

/// A plain-text report for "Copy report".
pub fn report() -> String {
    let m = memory();
    let mut s = format!("Beckon {}\n", env!("CARGO_PKG_VERSION"));
    s.push_str("Startup:\n");
    if let Ok(p) = PHASES.lock() {
        for (name, ms) in p.iter() {
            s.push_str(&format!("  {name}: {ms} ms\n"));
        }
    }
    s.push_str(&format!(
        "Memory: working set {:.1} MB (peak {:.1} MB), private {:.1} MB\nHandles: {} GDI, {} USER\nWindow snapshots: {} ({} KB)\nUp: {} min\n",
        m.working_mb,
        m.peak_working_mb,
        m.private_mb,
        m.gdi,
        m.user,
        crate::snapshot::count().0,
        crate::snapshot::count().1,
        elapsed_ms() / 60_000
    ));
    s.push_str(&counters());
    s.push_str(&threads());
    s
}

/// Ready time in ms, for the About page.
pub fn ready_ms() -> Option<u128> {
    PHASES
        .lock()
        .ok()?
        .iter()
        .find(|(n, _)| *n == "ready")
        .map(|(_, ms)| *ms)
}

// ---------- Per-part CPU counters ----------
//
// Each background check wraps its work in `probe("name")`. The guard adds the
// calling thread's CPU cycles and the wall time to that name's totals, which are
// logged with the memory line and shown in "Copy report". Cheap enough to
// leave on: two QueryThreadCycleTime calls and a short lock per call.

#[derive(Default, Clone, Copy)]
struct Tally {
    calls: u64,
    cycles: u64,
    wall_us: u64,
    /// The longest single call (several calls added at once don't count).
    max_us: u64,
}

static TALLIES: Mutex<Vec<(&'static str, Tally)>> = Mutex::new(Vec::new());

fn thread_cycles() -> u64 {
    use windows::Win32::System::Threading::GetCurrentThread;
    use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let mut c = 0u64;
    unsafe {
        let _ = QueryThreadCycleTime(GetCurrentThread(), &mut c);
    }
    c
}

/// Counts one call of `name`; the work done until the guard drops is billed to it.
pub struct Probe {
    name: &'static str,
    cycles: u64,
    start: Instant,
}

pub fn probe(name: &'static str) -> Probe {
    Probe {
        name,
        cycles: thread_cycles(),
        start: Instant::now(),
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let cycles = thread_cycles().saturating_sub(self.cycles);
        let wall_us = self.start.elapsed().as_micros() as u64;
        add(self.name, 1, cycles, wall_us);
    }
}

/// Counts an event that does no measurable work itself (hook calls).
pub fn count(name: &'static str) {
    add(name, 1, 0, 0);
}

/// Counts `n` events at once, for callers that keep their own tally so they
/// don't take the counters' lock on every event (the mouse hook).
pub fn count_many(name: &'static str, n: u64) {
    add(name, n, 0, 0);
}

fn add(name: &'static str, calls: u64, cycles: u64, wall_us: u64) {
    // A count may get lost, but the input hooks never wait for another thread.
    if let Ok(mut t) = TALLIES.try_lock() {
        let i = match t.iter().position(|(n, _)| *n == name) {
            Some(i) => i,
            None => {
                t.push((name, Tally::default()));
                t.len() - 1
            }
        };
        let e = &mut t[i].1;
        e.calls += calls;
        e.cycles += cycles;
        e.wall_us += wall_us;
        if calls == 1 {
            e.max_us = e.max_us.max(wall_us);
        }
    }
}

/// Process CPU time (user + kernel) in ms since start.
fn process_cpu_ms() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut a, mut b, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) / 10_000;
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u).is_err() {
            return 0;
        }
    }
    ft(k) + ft(u)
}

/// The counters as text lines, busiest first.
pub fn counters() -> String {
    let up_ms = elapsed_ms().max(1) as f64;
    let cpu = process_cpu_ms() as f64;
    let mut s = format!(
        "CPU: {:.0} ms in {:.0} min = {:.2}% of one core on average\n",
        cpu,
        up_ms / 60_000.0,
        cpu / up_ms * 100.0
    );
    let mut list: Vec<(&'static str, Tally)> =
        TALLIES.lock().map(|t| t.clone()).unwrap_or_default();
    list.sort_by_key(|(_, t)| std::cmp::Reverse(t.cycles));
    let up_min = (up_ms / 60_000.0).max(1.0 / 60.0);
    for (name, t) in list {
        s.push_str(&format!(
            "  {name}: {} calls ({:.1}/min), {:.1} M cycles ({:.2} M/min), {} ms wall, slowest {:.1} ms\n",
            t.calls,
            t.calls as f64 / up_min,
            t.cycles as f64 / 1e6,
            t.cycles as f64 / 1e6 / up_min,
            t.wall_us / 1000,
            t.max_us as f64 / 1000.0
        ));
    }
    s.push_str(&messages());
    s
}

// ---------- The main thread's messages ----------
//
// The probes only cover what someone thought of wrapping. The message loop
// bills every cycle of the main thread to the message it was handling, or to
// the wait before it (which is where Windows runs the input hooks and hands
// over messages other programs send), so nothing stays unexplained.

struct Messages {
    /// Cycles and time at the last step of the loop.
    at: u64,
    at_time: Instant,
    wait: u64,
    /// By window class and message: calls, cycles, longest in microseconds.
    by: HashMap<(usize, u32), (u64, u64, u64)>,
    names: HashMap<usize, String>,
}

thread_local! {
    static MESSAGES: std::cell::RefCell<Messages> = std::cell::RefCell::new(Messages {
        at: thread_cycles(),
        at_time: Instant::now(),
        wait: 0,
        by: HashMap::new(),
        names: HashMap::new(),
    });
}

/// What a message is billed to: its window's class and its number.
#[derive(Clone, Copy)]
pub struct Bill(usize, u32);

/// Call when GetMessage came back with `msg`, before handling it (its window
/// may be gone afterwards).
pub fn message_got(msg: &windows::Win32::UI::WindowsAndMessaging::MSG) -> Bill {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassLongPtrW, GetClassNameW, GCW_ATOM};
    let class = match msg.hwnd.is_invalid() {
        true => 0,
        false => unsafe { GetClassLongPtrW(msg.hwnd, GCW_ATOM) },
    };
    MESSAGES.with_borrow_mut(|m| {
        let now = thread_cycles();
        m.wait += now.saturating_sub(m.at);
        m.at = now;
        m.at_time = Instant::now();
        m.names.entry(class).or_insert_with(|| {
            let mut buf = [0u16; 128];
            let n = match class {
                0 => 0,
                _ => unsafe { GetClassNameW(msg.hwnd, &mut buf) },
            };
            match n {
                0 => "(no window)".into(),
                n => String::from_utf16_lossy(&buf[..n as usize]),
            }
        });
    });
    Bill(class, msg.message)
}

/// Call when the message has been handled.
pub fn message_done(bill: Bill) {
    MESSAGES.with_borrow_mut(|m| {
        let now = thread_cycles();
        let spent = now.saturating_sub(m.at);
        let took = m.at_time.elapsed().as_micros() as u64;
        m.at = now;
        m.at_time = Instant::now();
        let e = m.by.entry((bill.0, bill.1)).or_default();
        e.0 += 1;
        e.1 += spent;
        e.2 = e.2.max(took);
    });
}

/// The costliest messages of the calling thread as text lines. Empty on a
/// thread without the counted message loop.
fn messages() -> String {
    MESSAGES.with_borrow(|m| {
        if m.by.is_empty() {
            return String::new();
        }
        let total: u64 = m.by.values().map(|v| v.1).sum::<u64>() + m.wait;
        let pct = |c: u64| c as f64 / total.max(1) as f64 * 100.0;
        let mut s = format!(
            "Main thread, {:.0} M cycles: {:.1}% waiting (input hooks and sent messages), rest by message:\n",
            total as f64 / 1e6,
            pct(m.wait)
        );
        let mut list: Vec<_> = m.by.iter().collect();
        list.sort_by_key(|(_, v)| std::cmp::Reverse(v.1));
        for ((class, msg), (calls, cycles, max)) in list.iter().take(16) {
            s.push_str(&format!(
                "  {} {msg:#06x}: {calls} calls, {:.1}%, slowest {:.1} ms\n",
                m.names.get(class).map_or("?", String::as_str),
                pct(*cycles),
                *max as f64 / 1000.0
            ));
        }
        s
    })
}

// ---------- Per-thread CPU ----------
//
// The probes above only see the work Beckon wraps itself. Per-thread times show
// everything else: window messages nobody probes, and the threads that system
// libraries start inside Beckon (graphics driver, composition, COM, audio).

/// Names the calling thread, so the per-thread list shows it.
pub fn name_thread(name: &str) {
    use windows::core::HSTRING;
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadDescription};
    unsafe {
        let _ = SetThreadDescription(GetCurrentThread(), &HSTRING::from(name));
    }
}

/// The module a thread started in (for threads without a name), like "d3d11.dll".
fn start_module(thread: windows::Win32::Foundation::HANDLE) -> Option<String> {
    use windows::core::{s, w};

    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type QueryFn = unsafe extern "system" fn(
        windows::Win32::Foundation::HANDLE,
        u32,
        *mut core::ffi::c_void,
        u32,
        *mut u32,
    ) -> i32;
    const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;
    unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let f: QueryFn =
            std::mem::transmute(GetProcAddress(ntdll, s!("NtQueryInformationThread"))?);
        let mut addr: usize = 0;
        let status = f(
            thread,
            THREAD_QUERY_SET_WIN32_START_ADDRESS,
            &mut addr as *mut usize as *mut _,
            std::mem::size_of::<usize>() as u32,
            std::ptr::null_mut(),
        );
        if status < 0 || addr == 0 {
            return None;
        }
        crate::crash::module_at(addr).map(|(name, _)| name.to_lowercase())
    }
}

/// CPU time of each live thread, grouped by name (or start module), busiest first.
pub fn threads() -> String {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, GetCurrentThreadId, GetThreadDescription, GetThreadTimes, OpenThread,
        THREAD_QUERY_LIMITED_INFORMATION,
    };
    let pid = unsafe { GetCurrentProcessId() };
    let me = unsafe { GetCurrentThreadId() };
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) / 10_000;
    let mut groups: Vec<(String, u64, u32)> = Vec::new();
    let mut live_ms = 0u64;
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else {
            return String::new();
        };
        let mut e = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut ok = Thread32First(snap, &mut e).is_ok();
        while ok {
            if e.th32OwnerProcessID == pid {
                if let Ok(h) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, e.th32ThreadID) {
                    let (mut a, mut b, mut k, mut u) = (
                        FILETIME::default(),
                        FILETIME::default(),
                        FILETIME::default(),
                        FILETIME::default(),
                    );
                    if GetThreadTimes(h, &mut a, &mut b, &mut k, &mut u).is_ok() {
                        let ms = ft(k) + ft(u);
                        live_ms += ms;
                        let named = GetThreadDescription(h)
                            .ok()
                            .and_then(|p| {
                                let s = p.to_string().ok();
                                let _ = windows::Win32::Foundation::LocalFree(Some(
                                    windows::Win32::Foundation::HLOCAL(p.0 as *mut _),
                                ));
                                s
                            })
                            .filter(|s| !s.is_empty());
                        let name = match named {
                            Some(n) => n,
                            None if e.th32ThreadID == me => "(this report's thread)".into(),
                            None => format!(
                                "unnamed, from {}",
                                start_module(h).unwrap_or_else(|| "?".into())
                            ),
                        };
                        match groups.iter_mut().find(|g| g.0 == name) {
                            Some(g) => {
                                g.1 += ms;
                                g.2 += 1;
                            }
                            None => groups.push((name, ms, 1)),
                        }
                    }
                    let _ = CloseHandle(h);
                }
            }
            ok = Thread32Next(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.1));
    let up_ms = elapsed_ms().max(1) as f64;
    let total = process_cpu_ms();
    let mut s = format!(
        "Threads ({} live):\n",
        groups.iter().map(|g| g.2).sum::<u32>()
    );
    for (name, ms, n) in groups.iter().take(16) {
        s.push_str(&format!(
            "  {name}{}: {ms} ms ({:.3}% of a core)\n",
            if *n > 1 {
                format!(" x{n}")
            } else {
                String::new()
            },
            *ms as f64 / up_ms * 100.0
        ));
    }
    if groups.len() > 16 {
        let rest: u64 = groups.iter().skip(16).map(|g| g.1).sum();
        s.push_str(&format!(
            "  {} more threads: {rest} ms\n",
            groups.len() - 16
        ));
    }
    s.push_str(&format!(
        "  threads that already ended: {} ms\n",
        total.saturating_sub(live_ms)
    ));
    s
}
