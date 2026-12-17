//! The bar's performance widget: CPU, GPU and memory use, sampled every two
//! seconds while the widget is on (`[bar] perf_widget`, off by default).
//!
//! CPU comes from GetSystemTimes, memory from GlobalMemoryStatusEx and GPU
//! from the "GPU Engine" performance counters (the busiest engine type, the
//! way Task Manager shows it).

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;

#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub cpu: f32,
    pub gpu: Option<f32>,
    pub ram: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
}

#[derive(Default)]
struct State {
    times: Option<(u64, u64, u64)>,
    sample: Sample,
    query: Option<(PDH_HQUERY, PDH_HCOUNTER)>,
    gpu_failed: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

fn cpu(state: &mut State) -> f32 {
    let (mut idle, mut kernel, mut user) = Default::default();
    if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
        return state.sample.cpu;
    }
    let now = (ft(idle), ft(kernel), ft(user));
    let out = match state.times {
        Some((i0, k0, u0)) => {
            let idle = now.0.saturating_sub(i0) as f64;
            // Kernel time includes idle time.
            let total = (now.1.saturating_sub(k0) + now.2.saturating_sub(u0)) as f64;
            if total > 0.0 {
                ((1.0 - idle / total) * 100.0).clamp(0.0, 100.0) as f32
            } else {
                state.sample.cpu
            }
        }
        None => 0.0,
    };
    state.times = Some(now);
    out
}

fn gpu(state: &mut State) -> Option<f32> {
    if state.gpu_failed {
        return None;
    }
    unsafe {
        if state.query.is_none() {
            let mut q = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut q) != 0 {
                state.gpu_failed = true;
                return None;
            }
            let mut c = PDH_HCOUNTER::default();
            if PdhAddEnglishCounterW(q, w!("\\GPU Engine(*)\\Utilization Percentage"), 0, &mut c)
                != 0
            {
                let _ = PdhCloseQuery(q);
                state.gpu_failed = true;
                return None;
            }
            let _ = PdhCollectQueryData(q);
            state.query = Some((q, c));
            return None; // rates need two samples
        }
        let (q, c) = state.query?;
        if PdhCollectQueryData(q) != 0 {
            return None;
        }
        let mut size = 0u32;
        let mut count = 0u32;
        let _ = PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, None);
        if size == 0 {
            return None;
        }
        // The buffer holds the items followed by their name strings.
        let n = size as usize / std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>() + 1;
        let mut buf = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); n];
        if PdhGetFormattedCounterArrayW(
            c,
            PDH_FMT_DOUBLE,
            &mut size,
            &mut count,
            Some(buf.as_mut_ptr()),
        ) != 0
        {
            return None;
        }
        // Sum per engine type ("engtype_3D", "engtype_VideoDecode"...), show the busiest.
        let mut by_type: Vec<(String, f64)> = Vec::new();
        for item in buf.iter().take(count as usize) {
            if item.FmtValue.CStatus != 0 {
                continue;
            }
            let name = item.szName.to_string().unwrap_or_default();
            // Busiest engine type per adapter, so two GPUs don't add up.
            let luid = name
                .split("_luid_")
                .nth(1)
                .and_then(|r| r.split("_phys").next())
                .unwrap_or("");
            let kind = format!("{luid}/{}", name.rsplit("engtype_").next().unwrap_or(""));
            let v = item.FmtValue.Anonymous.doubleValue;
            match by_type.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, s)) => *s += v,
                None => by_type.push((kind, v)),
            }
        }
        let max = by_type.iter().map(|(_, v)| *v).fold(0.0, f64::max);
        Some(max.clamp(0.0, 100.0) as f32)
    }
}

fn ram() -> (f32, f32, f32) {
    let mut m = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_err() {
        return (0.0, 0.0, 0.0);
    }
    let gb = 1024.0 * 1024.0 * 1024.0;
    let total = m.ullTotalPhys as f32 / gb;
    let used = (m.ullTotalPhys - m.ullAvailPhys) as f32 / gb;
    (m.dwMemoryLoad as f32, used, total)
}

/// Takes a new sample if the last one is older than 1.5 s; returns the latest.
/// Latest sample, written by the sampling thread.
static LATEST: std::sync::Mutex<Option<Sample>> = std::sync::Mutex::new(None);
/// When the bar last asked for numbers (seconds); the thread stops when nobody does.
static WANTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn take_sample(s: &mut State) -> Sample {
    let cpu = cpu(s);
    let gpu = gpu(s).or(if s.gpu_failed { None } else { s.sample.gpu });
    let (ram, used, total) = ram();
    s.sample = Sample {
        cpu,
        gpu,
        ram,
        ram_used_gb: used,
        ram_total_gb: total,
    };
    s.sample
}

/// Asks for fresh numbers and returns the latest. Sampling (the GPU counters
/// can take a while) runs on its own thread, never on the bar's.
pub fn sample() -> Sample {
    use std::sync::atomic::Ordering;
    WANTED.store(crate::util::now_secs(), Ordering::Relaxed);
    if !RUNNING.swap(true, Ordering::SeqCst) {
        let spawned = std::thread::Builder::new()
            .name("beckon-perf".into())
            .spawn(|| {
                STATE.with(|st| {
                    let mut st = st.borrow_mut();
                    loop {
                        let smp = take_sample(&mut st);
                        if let Ok(mut l) = LATEST.lock() {
                            *l = Some(smp);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        let idle =
                            crate::util::now_secs().saturating_sub(WANTED.load(Ordering::Relaxed));
                        if idle > 10 {
                            break;
                        }
                    }
                    if let Some((q, _)) = st.query.take() {
                        unsafe {
                            let _ = PdhCloseQuery(q);
                        }
                    }
                });
                RUNNING.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
    latest()
}

/// The latest sample without taking a new one.
pub fn latest() -> Sample {
    LATEST.lock().ok().and_then(|l| *l).unwrap_or_default()
}

/// What the widget shows: "CPU 12%  GPU 30%  RAM 45%".
pub fn label(s: &Sample) -> String {
    let mut t = format!("CPU {:.0}%", s.cpu);
    if let Some(g) = s.gpu {
        t.push_str(&format!("   GPU {g:.0}%"));
    }
    t.push_str(&format!("   RAM {:.0}%", s.ram));
    t
}

/// The hover tip.
pub fn tip(s: &Sample) -> String {
    let mut t = format!("Processor: {:.0}%", s.cpu);
    match s.gpu {
        Some(g) => t.push_str(&format!("\nGraphics: {g:.0}%")),
        None => t.push_str("\nGraphics: not available"),
    }
    t.push_str(&format!(
        "\nMemory: {:.0}% ({:.1} of {:.1} GB)\nClick for Task Manager",
        s.ram, s.ram_used_gb, s.ram_total_gb
    ));
    t
}
