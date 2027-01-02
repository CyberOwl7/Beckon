//! The Wi-Fi signal on the bar (`[bar] wifi_signal`) and on the Wi-Fi button
//! in quick settings.
//!
//! The strength is Windows' own number of bars, 0 to 5. The Native Wi-Fi API
//! knows it exactly, but Windows 11 ties that to the location permission, and
//! asks for it; the connection profiles used here need no permission.
//!
//! A thread reads it when the network or the radio changes, and every
//! 15 seconds while connected and the screen is on: Windows doesn't tell when
//! only the strength changes.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Devices::Radios::{Radio, RadioKind};
use windows::Foundation::TypedEventHandler;
use windows::Networking::Connectivity::{
    NetworkConnectivityLevel, NetworkInformation, NetworkStatusChangedEventHandler,
};

use crate::render::{Painter, RectF, Rgba};

/// Tells the main window that the signal changed.
pub const WM_BECKON_WIFI: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 84;

/// Wi-Fi that is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    NotConnected,
    Connected {
        name: String,
        /// 0 to 5; None if Windows doesn't say.
        bars: Option<u8>,
    },
}

/// None while Wi-Fi is off, missing or not read yet.
static NOW: Mutex<Option<Signal>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static SCREEN_ON: AtomicBool = AtomicBool::new(true);
static MAIN: AtomicIsize = AtomicIsize::new(0);
/// Set when something changed; the condvar ends the thread's sleep.
static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Between reads while connected.
const CONNECTED_READ: Duration = Duration::from_secs(15);
/// Changes come in bursts, and Windows takes a moment to note them.
const SETTLE: Duration = Duration::from_millis(400);
/// Another read this long after a change: the strength comes in late.
const FOLLOW_UP: Duration = Duration::from_secs(3);

/// The Windows settings page for Wi-Fi.
pub const SETTINGS: &str = "ms-settings:network-wifi";

const FULL: char = '\u{E701}';

impl Signal {
    /// The part of the symbol that is lit: a dot and up to three waves.
    fn lit(&self) -> Option<char> {
        match self {
            Signal::NotConnected => None,
            Signal::Connected { bars, .. } => Some(match bars {
                Some(0 | 1) => '\u{E872}',
                Some(2) => '\u{E873}',
                Some(3) => '\u{E874}',
                _ => FULL,
            }),
        }
    }

    /// Hover text: "Home: good (4 of 5)".
    pub fn tip(&self) -> String {
        let Signal::Connected { name, bars } = self else {
            return "Wi-Fi: not connected".into();
        };
        let name = if name.is_empty() { "Wi-Fi" } else { name };
        let Some(bars) = bars else {
            return format!("{name}: connected");
        };
        format!("{name}: {} ({bars} of 5)", word(*bars))
    }

    /// The same, short, for under "Wi-Fi": "Home, good".
    pub fn state(&self) -> String {
        match self {
            Signal::NotConnected => "Not connected".into(),
            Signal::Connected { name, bars } => match (name.is_empty(), bars) {
                (true, None) => "Connected".into(),
                (true, Some(b)) => format!("Connected, {}", word(*b)),
                (false, None) => name.clone(),
                (false, Some(b)) => format!("{name}, {}", word(*b)),
            },
        }
    }
}

fn word(bars: u8) -> &'static str {
    match bars {
        0 | 1 => "very weak",
        2 => "weak",
        3 => "fair",
        4 => "good",
        _ => "excellent",
    }
}

/// Draws the Wi-Fi symbol in `r`: its lit part in `c`, over a faint whole one.
pub fn draw(p: &Painter, r: RectF, size: f32, signal: &Signal, c: Rgba) {
    let lit = signal.lit();
    if lit != Some(FULL) {
        p.glyph(FULL, r, size, c.fade(0.35));
    }
    if let Some(g) = lit {
        p.glyph(g, r, size, c);
    }
}

/// The signal, if Wi-Fi is on.
pub fn current() -> Option<Signal> {
    NOW.lock().ok()?.clone()
}

/// The signal, if the bar shows it.
pub fn for_bar(cfg: &crate::config::Bar) -> Option<Signal> {
    cfg.wifi_signal.then(current).flatten()
}

fn wake() {
    if let Ok(mut w) = WAKE.0.lock() {
        *w = true;
        WAKE.1.notify_all();
    }
}

/// The screen went on or off.
pub fn screen_on(on: bool) {
    if !SCREEN_ON.swap(on, Ordering::SeqCst) && on {
        wake();
    }
}

/// Keeps the signal up to date for the bar, or stops that. `main` gets
/// WM_BECKON_WIFI when it changes.
pub fn set_enabled(on: bool, main: isize) {
    MAIN.store(main, Ordering::SeqCst);
    if ENABLED.swap(on, Ordering::SeqCst) != on && !on {
        wake();
    }
    if on && !RUNNING.swap(true, Ordering::SeqCst) {
        let started = crate::util::spawn_com("beckon-wifi", || {
            follow();
            RUNNING.store(false, Ordering::SeqCst);
            // Turned back on while we were finishing: keep going.
            if ENABLED.load(Ordering::SeqCst) {
                set_enabled(true, MAIN.load(Ordering::SeqCst));
            }
        });
        if started.is_err() {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
}

/// Quick settings opened, or its button switched Wi-Fi: read the signal now,
/// also when the bar doesn't show it.
pub fn refresh_soon() {
    if RUNNING.load(Ordering::SeqCst) {
        wake();
        return;
    }
    let _ = crate::util::spawn_com("beckon-wifi", || {
        publish(read(crate::toggles::wifi_on()));
    });
}

/// Reads the signal whenever it may have changed, until switched off.
fn follow() {
    let told =
        NetworkInformation::NetworkStatusChanged(&NetworkStatusChangedEventHandler::new(|_| {
            wake();
            Ok(())
        }));
    if let Err(e) = &told {
        tracing::warn!("not told when the network changes: {e}");
    }
    let mut radios = Vec::new();
    let mut on = None;
    let mut changed = true;
    while ENABLED.load(Ordering::SeqCst) {
        if changed {
            // An adapter may have come or gone.
            unwatch(&mut radios);
            radios = watch_radios().unwrap_or_default();
            on = crate::toggles::wifi_on();
        }
        let signal = read(on);
        let connected = matches!(signal, Some(Signal::Connected { .. }));
        publish(signal);
        let next = if changed {
            Some(FOLLOW_UP)
        } else {
            (connected && SCREEN_ON.load(Ordering::SeqCst)).then_some(CONNECTED_READ)
        };
        changed = sleep(next);
        if changed {
            std::thread::sleep(SETTLE);
            // What came in meanwhile is covered by the read that follows.
            if let Ok(mut w) = WAKE.0.lock() {
                *w = false;
            }
        }
    }
    unwatch(&mut radios);
    if let Ok(t) = told {
        let _ = NetworkInformation::RemoveNetworkStatusChanged(t);
    }
}

/// Sleeps for `time`, or without end; whether a change ended it.
fn sleep(time: Option<Duration>) -> bool {
    let until = time.map(|t| Instant::now() + t);
    let Ok(mut w) = WAKE.0.lock() else {
        std::thread::sleep(CONNECTED_READ);
        return false;
    };
    loop {
        if std::mem::take(&mut *w) {
            return true;
        }
        let woken = match until {
            None => WAKE.1.wait(w).ok(),
            Some(t) => {
                let left = t.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                WAKE.1.wait_timeout(w, left).ok().map(|(g, _)| g)
            }
        };
        match woken {
            Some(g) => w = g,
            None => return false,
        }
    }
}

/// Reads the signal; `on` is whether a Wi-Fi radio is on, None without one.
fn read(on: Option<bool>) -> Option<Signal> {
    if let Some(s) = simulated() {
        return s;
    }
    if on == Some(false) {
        return None;
    }
    match connected() {
        Ok(Some(s)) => Some(s),
        Ok(None) => on.map(|_| Signal::NotConnected),
        Err(e) => {
            tracing::warn!("Wi-Fi signal not readable: {e}");
            on.map(|_| Signal::NotConnected)
        }
    }
}

/// The network Wi-Fi is connected to. Asked of every connection, because with
/// a cable plugged in as well Wi-Fi isn't the one the internet goes through.
fn connected() -> windows::core::Result<Option<Signal>> {
    let list = NetworkInformation::GetConnectionProfiles()?;
    for i in 0..list.Size()? {
        let p = list.GetAt(i)?;
        if !p.IsWlanConnectionProfile()?
            || p.GetNetworkConnectivityLevel()? == NetworkConnectivityLevel::None
        {
            continue;
        }
        let name = p
            .WlanConnectionProfileDetails()
            .and_then(|d| d.GetConnectedSsid())
            .or_else(|_| p.ProfileName())
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        // An error here also stands for "no number".
        let bars = p.GetSignalBars().and_then(|b| b.Value()).ok();
        return Ok(Some(Signal::Connected { name, bars }));
    }
    Ok(None)
}

/// A signal to show instead of the real one, for trying it out on a PC without
/// Wi-Fi: `test-wifi.txt` next to the settings, with "off", "on" (but not
/// connected) or bars and a name, such as "3 Home". None without that file.
fn simulated() -> Option<Option<Signal>> {
    let path = crate::paths::config_dir().join("test-wifi.txt");
    Some(simulated_line(&std::fs::read_to_string(path).ok()?))
}

fn simulated_line(line: &str) -> Option<Signal> {
    let (first, name) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
    match first {
        "on" => Some(Signal::NotConnected),
        _ => Some(Signal::Connected {
            bars: Some(first.parse().ok().filter(|b| *b <= 5)?),
            name: name.into(),
        }),
    }
}

/// The Wi-Fi radios, each telling when it is switched on or off.
fn watch_radios() -> windows::core::Result<Vec<(Radio, i64)>> {
    let list = Radio::GetRadiosAsync()?.join()?;
    let mut watched = Vec::new();
    for i in 0..list.Size()? {
        let r = list.GetAt(i)?;
        if r.Kind()? == RadioKind::WiFi {
            let token = r.StateChanged(&TypedEventHandler::new(|_, _| {
                wake();
                Ok(())
            }))?;
            watched.push((r, token));
        }
    }
    Ok(watched)
}

fn unwatch(radios: &mut Vec<(Radio, i64)>) {
    for (r, token) in radios.drain(..) {
        let _ = r.RemoveStateChanged(token);
    }
}

/// Shows `found` everywhere if it is news.
fn publish(found: Option<Signal>) {
    let changed = NOW
        .lock()
        .is_ok_and(|mut now| std::mem::replace(&mut *now, found.clone()) != found);
    let main = MAIN.load(Ordering::SeqCst);
    if changed && main != 0 {
        crate::util::post(crate::util::isize_to_hwnd(main), WM_BECKON_WIFI, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(bars: Option<u8>) -> Signal {
        Signal::Connected {
            name: "Home".into(),
            bars,
        }
    }

    #[test]
    fn waves_follow_the_strength() {
        let lit = |b| bars(b).lit();
        assert_eq!(lit(Some(0)), Some('\u{E872}'));
        assert_eq!(lit(Some(1)), Some('\u{E872}'));
        assert_eq!(lit(Some(2)), Some('\u{E873}'));
        assert_eq!(lit(Some(3)), Some('\u{E874}'));
        assert_eq!(lit(Some(4)), Some(FULL));
        assert_eq!(lit(Some(5)), Some(FULL));
        assert_eq!(lit(None), Some(FULL));
        assert_eq!(Signal::NotConnected.lit(), None);
    }

    #[test]
    fn hover_text() {
        assert_eq!(bars(Some(4)).tip(), "Home: good (4 of 5)");
        assert_eq!(bars(None).tip(), "Home: connected");
        assert_eq!(Signal::NotConnected.tip(), "Wi-Fi: not connected");
    }

    #[test]
    fn lines_of_the_test_file() {
        assert_eq!(simulated_line("4 Home\r\n"), Some(bars(Some(4))));
        assert_eq!(simulated_line("on"), Some(Signal::NotConnected));
        assert_eq!(simulated_line("off"), None);
        assert_eq!(simulated_line("9 Home"), None);
        assert_eq!(simulated_line(""), None);
    }
}
