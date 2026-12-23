//! The thread the mouse and keyboard hooks run on. Windows holds back every
//! mouse move and key press until the hooks have answered, and removes a hook
//! that is late too often. So they get a thread that does nothing else: while
//! Beckon draws or opens something, the pointer and the keys still go through
//! at once.
//!
//! What a hook sees that Beckon has to act on is posted to the main thread's
//! windows. Settings go the other way: as statics the hooks read, or as orders
//! for this thread.

use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP,
    WM_USER,
};

use crate::mouse::MouseHooks;
use crate::winkey::{KeyOptions, WinKeyHook};

/// Tells the thread there are orders.
const WM_ORDERS: u32 = WM_APP + 1;

enum Order {
    /// Install the mouse hooks (again).
    Mouse,
    /// Install the keyboard hook (again) with these options, or take it out.
    Keys(Option<KeyOptions>),
    /// Forget keys whose release may have been missed.
    ForgetKeys,
    Stop,
}

struct Desk {
    /// The hook thread, once it takes messages.
    thread: Option<u32>,
    orders: Vec<Order>,
}

static DESK: Mutex<Desk> = Mutex::new(Desk {
    thread: None,
    orders: Vec::new(),
});

fn desk() -> MutexGuard<'static, Desk> {
    DESK.lock().unwrap_or_else(|e| e.into_inner())
}

fn order(o: Order) {
    let mut d = desk();
    d.orders.push(o);
    // Not there yet: it looks at its orders when it starts.
    if let Some(id) = d.thread {
        unsafe {
            let _ = PostThreadMessageW(id, WM_ORDERS, WPARAM(0), LPARAM(0));
        }
    }
}

/// Starts the thread and installs the mouse hooks. `main` gets what they see.
pub fn start(main: HWND) {
    crate::mouse::set_target(main);
    crate::winkey::set_target(main);
    order(Order::Mouse);
    let started = std::thread::Builder::new()
        .name("input hooks".into())
        .stack_size(256 * 1024)
        .spawn(run);
    if let Err(e) = started {
        tracing::error!("no thread for the input hooks: {e}");
    }
}

/// Takes the hooks out and ends the thread.
pub fn stop() {
    order(Order::Stop);
}

/// Installs the mouse hooks again (Windows dropped them).
pub fn renew_mouse() {
    order(Order::Mouse);
}

/// Installs the keyboard hook with these options; None takes it out.
pub fn set_keys(options: Option<KeyOptions>) {
    order(Order::Keys(options));
}

/// Forgets held keys (see `winkey::reset_held`).
pub fn forget_keys() {
    order(Order::ForgetKeys);
}

fn run() {
    crate::stats::name_thread("input hooks");
    let mut msg = MSG::default();
    let me = unsafe {
        // The hooks take microseconds, and the pointer waits for them: they go
        // before whatever keeps the processor busy.
        if let Err(e) = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) {
            tracing::warn!("input hooks run at normal priority: {e}");
        }
        // For the shell's answer on full-screen apps.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Makes the message queue, so that orders can be posted.
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        GetCurrentThreadId()
    };
    desk().thread = Some(me);
    let mut mouse: Option<MouseHooks> = None;
    let mut keys: Option<WinKeyHook> = None;
    loop {
        let orders = std::mem::take(&mut desk().orders);
        for o in orders {
            match o {
                Order::Mouse => {
                    // Out first: a second live hook would double every gesture.
                    drop(mouse.take());
                    mouse = MouseHooks::install()
                        .map_err(|e| tracing::error!("mouse hook failed: {e}"))
                        .ok();
                }
                Order::Keys(options) => {
                    drop(keys.take());
                    keys = options.and_then(|o| {
                        WinKeyHook::install(o)
                            .map_err(|e| tracing::error!("keyboard hook failed: {e}"))
                            .ok()
                    });
                }
                Order::ForgetKeys => crate::winkey::reset_held(),
                Order::Stop => {
                    desk().thread = None;
                    return;
                }
            }
        }
        // The hooks are called from in here.
        loop {
            match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
                0 | -1 => return,
                _ if msg.hwnd.is_invalid() && msg.message == WM_ORDERS => break,
                _ => unsafe {
                    DispatchMessageW(&msg);
                },
            }
        }
    }
}
