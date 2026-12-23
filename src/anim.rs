//! Motion: whether Beckon animates at all.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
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
