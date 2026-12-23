//! Motion: whether Beckon animates, how long things take, the curves they
//! follow, and the clock for animations Beckon paints itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{s, w};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_APP,
};

use crate::config::Animations;

static ON: AtomicBool = AtomicBool::new(true);

thread_local! {
    static LOGGED: std::cell::Cell<Option<(bool, bool)>> = const { std::cell::Cell::new(None) };
}

/// Whether things slide and fade. When false they jump to where they end.
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Takes over the setting (at start, on a config change, and when Windows'
/// own switch changes).
pub fn set(mode: Animations) {
    let windows = windows_animates();
    let on = match mode {
        Animations::On => true,
        Animations::Windows => windows,
        Animations::Off => false,
    };
    ON.store(on, Ordering::Relaxed);
    if LOGGED.with(|l| l.replace(Some((on, windows)))) != Some((on, windows)) {
        tracing::info!(on, windows, "animations");
    }
}

/// Windows' "Animation effects" switch (Settings > Accessibility > Visual effects).
fn windows_animates() -> bool {
    let mut on = windows::core::BOOL(1);
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_err() || on.as_bool()
}

// ---------- Timings ----------

/// A bar sliding in from the screen edge, and out again.
pub const BAR_IN_MS: u32 = 170;
pub const BAR_OUT_MS: u32 = 140;
/// Icons moving to new places on a bar.
pub const GLIDE_MS: u32 = 170;
/// Start, menus and other panels coming up. They close at once.
pub const PANEL_IN_MS: u32 = 150;
/// Pop-ups that come and go by themselves: volume, notifications, previews.
pub const POPUP_IN_MS: u32 = 100;
pub const POPUP_OUT_MS: u32 = 150;
/// Button names, and the Alt+Tab switcher coming up.
pub const TIP_MS: u32 = 80;

// ---------- Curves ----------

/// How a movement spends its time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Curve {
    /// Starts fast and settles: for things that arrive or answer the user.
    Out,
    /// Starts slowly and speeds up: for things that leave.
    In,
}

impl Curve {
    /// How far along the movement is when `t` (0 to 1) of its time is over.
    pub fn at(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Curve::Out => 1.0 - (1.0 - t).powi(3),
            Curve::In => t * t,
        }
    }

    /// The same curve over `distance` in `secs` seconds, as the factors of
    /// t, t² and t³ (what a DirectComposition animation takes).
    pub fn factors(self, distance: f32, secs: f32) -> (f32, f32, f32) {
        let (d, s) = (distance, secs.max(0.001));
        match self {
            Curve::Out => (3.0 * d / s, -3.0 * d / (s * s), d / (s * s * s)),
            Curve::In => (0.0, d / (s * s), 0.0),
        }
    }
}

/// A value on its way from one number to another.
#[derive(Debug, Clone, Copy)]
pub struct Run {
    from: f32,
    to: f32,
    start: Instant,
    ms: u32,
    curve: Curve,
}

impl Run {
    pub fn new(from: f32, to: f32, ms: u32, curve: Curve) -> Run {
        Run {
            from,
            to,
            start: Instant::now(),
            ms,
            curve,
        }
    }

    fn after(&self, passed: Duration) -> f32 {
        if passed.as_millis() >= self.ms as u128 {
            return self.to;
        }
        let t = passed.as_secs_f32() * 1000.0 / self.ms as f32;
        self.from + (self.to - self.from) * self.curve.at(t)
    }

    pub fn now(&self) -> f32 {
        self.after(self.start.elapsed())
    }

    pub fn done(&self) -> bool {
        self.start.elapsed().as_millis() >= self.ms as u128
    }

    /// Where it ends.
    pub fn end(&self) -> f32 {
        self.to
    }
}

// ---------- Frames ----------
//
// What the compositor can move by itself (a whole bar sliding) needs no
// frames. The rest is painted: a window asks for its next frame with
// `next_frame` and gets one WM_FRAME when the screen is about to refresh. The
// thread behind it sleeps while nobody asks.

/// Posted to a window that asked for a frame.
pub const WM_FRAME: u32 = WM_APP + 80;

/// Painted animations run at the screen's rate, or half of it above ~110 Hz.
const MIN_STEP: Duration = Duration::from_millis(9);

static ASKED: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static WAKE: Condvar = Condvar::new();
static CLOCK: Once = Once::new();

/// Sends `hwnd` one WM_FRAME at the next screen refresh.
pub fn next_frame(hwnd: HWND) {
    CLOCK.call_once(|| {
        let started = std::thread::Builder::new()
            .name("frame clock".into())
            .stack_size(128 * 1024)
            .spawn(clock);
        if let Err(e) = started {
            tracing::error!("no frame clock: {e}");
        }
    });
    let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    let h = hwnd.0 as isize;
    if !asked.contains(&h) {
        asked.push(h);
        WAKE.notify_one();
    }
}

fn clock() {
    crate::stats::name_thread("frame clock");
    let mut last = Instant::now();
    loop {
        {
            let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
            while asked.is_empty() {
                asked = WAKE.wait(asked).unwrap_or_else(|e| e.into_inner());
            }
        }
        loop {
            wait_for_refresh();
            if last.elapsed() >= MIN_STEP {
                break;
            }
        }
        last = Instant::now();
        let asked = std::mem::take(&mut *ASKED.lock().unwrap_or_else(|e| e.into_inner()));
        for h in asked {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_FRAME, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Returns at the compositor's next frame.
fn wait_for_refresh() {
    type Wait = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;
    // Looked up by hand: a missing function must not keep Beckon from starting.
    static WAIT: OnceLock<Option<Wait>> = OnceLock::new();
    let wait = WAIT.get_or_init(|| unsafe {
        let dcomp = GetModuleHandleW(w!("dcomp.dll")).ok()?;
        let f = GetProcAddress(dcomp, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            Wait,
        >(f))
    });
    let started = Instant::now();
    if let Some(wait) = wait {
        unsafe { wait(0, std::ptr::null(), 50) };
    }
    // No clock to wait for (or it returned at once): about 60 a second.
    if started.elapsed() < Duration::from_micros(200) {
        std::thread::sleep(Duration::from_millis(2));
    }
    if wait.is_none() {
        std::thread::sleep(Duration::from_millis(14));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_compositor_runs_the_same_curve() {
        for curve in [Curve::Out, Curve::In] {
            let (d, s) = (72.0, 0.17);
            let (a, b, c) = curve.factors(d, s);
            for i in 0..=10 {
                let t = s * i as f32 / 10.0;
                let theirs = a * t + b * t * t + c * t * t * t;
                let ours = d * curve.at(i as f32 / 10.0);
                assert!((theirs - ours).abs() < 0.01, "{curve:?} at {i}/10");
            }
        }
    }

    #[test]
    fn a_run_starts_and_ends_where_it_should() {
        let r = Run::new(0.25, 1.0, 100, Curve::Out);
        assert_eq!(r.after(Duration::ZERO), 0.25);
        assert_eq!(r.after(Duration::from_millis(100)), 1.0);
        assert_eq!(r.after(Duration::from_secs(9)), 1.0);
        let half = r.after(Duration::from_millis(50));
        assert!(half > 0.7 && half < 1.0, "past the middle early: {half}");
        // Nothing to wait for when animations are off.
        assert_eq!(Run::new(0.0, 1.0, 0, Curve::In).now(), 1.0);
    }
}
