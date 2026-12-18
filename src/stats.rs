//! Startup timing and memory use, for the log and the "Copy report" button
//! on Settings > About. Startup phases are logged as they finish; memory is
//! logged a minute after start and then every 30 minutes.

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
    START.get().map(|s| s.elapsed().as_millis()).unwrap_or(0)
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
    tracing::info!("cpu counters:\n{}", counters());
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

fn add(name: &'static str, calls: u64, cycles: u64, wall_us: u64) {
    if let Ok(mut t) = TALLIES.lock() {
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
            "  {name}: {} calls ({:.1}/min), {:.1} M cycles ({:.2} M/min), {} ms wall\n",
            t.calls,
            t.calls as f64 / up_min,
            t.cycles as f64 / 1e6,
            t.cycles as f64 / 1e6 / up_min,
            t.wall_us / 1000
        ));
    }
    s
}
