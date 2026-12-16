//! Last-chance handlers: put the taskbar back before the process dies.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};

static RESTORING: AtomicBool = AtomicBool::new(false);

fn restore_once() {
    if !RESTORING.swap(true, Ordering::SeqCst) {
        crate::taskbar::restore_from_disk();
    }
}

unsafe extern "system" fn on_unhandled(_info: *const EXCEPTION_POINTERS) -> i32 {
    restore_once();
    EXCEPTION_CONTINUE_SEARCH
}

pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        restore_once();
        previous(info);
    }));
    unsafe {
        SetUnhandledExceptionFilter(Some(on_unhandled));
    }
}
