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
