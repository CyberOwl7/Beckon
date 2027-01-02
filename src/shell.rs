//! Beckon as the Windows shell: Explorer is not running and Beckon does its jobs.
//!
//! Two ways in:
//! - `beckon --shell-now` ("Try for this sign-in"): closes Explorer and starts
//!   Beckon with `--shell --session`. The next sign-in is normal Explorer.
//! - `beckon --shell` started by Windows at sign-in (the per-user Shell value).
//!
//! Way back: Ctrl+Win+Alt+E, Settings, `beckon --explorer`, quitting Beckon,
//! or the guard after repeated crashes. All of them end in `start_explorer`.
//!
//! Windows' Store-style apps (Settings, Store, Calculator) only start when the
//! shell infrastructure Explorer normally runs is there. ShellAppRuntime.exe
//! provides it on Windows 11, so it starts before Beckon's own windows.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, ERROR_SUCCESS, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, EndPaint, FillRect, HBRUSH, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_CREATED_NEW_KEY, REG_CREATE_KEY_DISPOSITION, REG_OPTION_VOLATILE,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenEventW, OpenProcess, SetEvent, TerminateProcess, WaitForSingleObject,
    EVENT_MODIFY_STATE, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static LEAVING: AtomicBool = AtomicBool::new(false);
static RUN_STARTUP: AtomicBool = AtomicBool::new(false);
static SHELL_HOOK_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The SHELLHOOK message the main window gets in shell mode (0 otherwise).
pub fn shell_hook_msg() -> u32 {
    SHELL_HOOK_MSG.load(Ordering::Relaxed)
}
static DESKTOP: AtomicIsize = AtomicIsize::new(0);

/// Hotkey id for Ctrl+Win+Alt+E (Bring back Explorer), on the main window.
pub const HOTKEY_EXPLORER: i32 = 0xBEC5;
/// Sent to Beckon's main window by `beckon --explorer`: hand the shell back to Explorer.
pub const WM_BECKON_SHELL_EXIT: u32 = WM_APP + 60;
/// Explorer's own "Exit Explorer" command (Ctrl+Shift+right-click on the taskbar).
const WM_EXIT_EXPLORER: u32 = WM_USER + 436;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// True while Beckon is the shell.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub fn set_active() {
    ACTIVE.store(true, Ordering::Relaxed);
}

/// Started by Windows at sign-in (not `--session`): the startup apps are ours to run.
pub fn set_run_startup() {
    RUN_STARTUP.store(true, Ordering::Relaxed);
}

pub fn run_startup() -> bool {
    RUN_STARTUP.load(Ordering::Relaxed)
}

/// For a restart after a crash: see `Mode::Shell`.
pub const STARTUP_ARG: &str = "--startup";

/// True once Beckon has started handing the shell back to Explorer.
pub fn leaving() -> bool {
    LEAVING.load(Ordering::Relaxed)
}

fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
}

fn shell_app_runtime() -> PathBuf {
    windows_dir().join("System32").join("ShellAppRuntime.exe")
}

fn shell_window() -> Option<HWND> {
    let h = unsafe { GetShellWindow() };
    (!h.is_invalid()).then_some(h)
}

/// Process ids of every running `exe_name` (case-insensitive file name) in this session.
pub fn pids_named(exe_name: &str) -> Vec<u32> {
    let mut pids = vec![0u32; 4096];
    let mut bytes = 0u32;
    let ok = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut bytes,
        )
    };
    if ok.is_err() {
        return Vec::new();
    }
    pids.truncate(bytes as usize / std::mem::size_of::<u32>());
    let mut my_session = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session);
    }
    pids.into_iter()
        .filter(|&pid| {
            let mut s = u32::MAX;
            unsafe { ProcessIdToSessionId(pid, &mut s) }.is_ok() && s == my_session
        })
        .filter(|&pid| {
            crate::util::exe_of_pid(pid).is_some_and(|p| {
                std::path::Path::new(&p)
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(exe_name))
            })
        })
        .collect()
}

/// Exit code for a process that owns the shell window. When such a process
/// goes, Windows starts the sign-in shell again, unless it ended with 1.
const EXIT_NO_SHELL_RESTART: u32 = 1;

/// Ends a process and waits up to `ms` for it to go. Windows does not start
/// the sign-in shell again if it was the one that owned the shell window.
fn end_process(pid: u32, ms: u32) {
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
            let _ = TerminateProcess(h, EXIT_NO_SHELL_RESTART);
            let _ = WaitForSingleObject(h, ms);
            let _ = CloseHandle(h);
        }
    }
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    done()
}

// ---------- Becoming the shell ----------

/// Starts ShellAppRuntime (Store-style app support) if nothing owns the shell
/// window yet, and waits up to 5 s for it. Runs before Beckon creates windows.
pub fn prepare() {
    if shell_window().is_some() {
        tracing::info!("a shell window already exists; not starting ShellAppRuntime");
        return;
    }
    let exe = shell_app_runtime();
    if !exe.exists() {
        tracing::warn!("ShellAppRuntime.exe not found; Store-style apps may not start");
        return;
    }
    if pids_named("ShellAppRuntime.exe").is_empty() {
        mark_startup_ran();
        match std::process::Command::new(&exe).spawn() {
            Ok(c) => tracing::info!(pid = c.id(), "ShellAppRuntime started"),
            Err(e) => {
                tracing::error!("could not start ShellAppRuntime: {e}");
                return;
            }
        }
    }
    if wait_until(Duration::from_secs(5), || shell_window().is_some()) {
        tracing::info!("ShellAppRuntime owns the shell window");
    } else {
        tracing::warn!("ShellAppRuntime did not create a shell window within 5 s");
    }
}

/// ShellAppRuntime, like Explorer, runs the Run keys once per sign-in unless
/// `Explorer\SessionInfo\<session>\RunStuffHasBeenRun` exists, and its run
/// ignores the on/off switches in Task Manager. Beckon runs the startup apps
/// itself (see `startup`), so it sets that marker first and stays the only
/// launcher. The key is volatile: it goes away at sign-out, as Explorer's does.
fn mark_startup_ran() {
    use windows::core::HSTRING;
    let mut session = 0u32;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }.is_err() {
        tracing::warn!("startup marker: no session id; ShellAppRuntime may run startup apps too");
        return;
    }
    let path = format!(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\SessionInfo\{session}\RunStuffHasBeenRun"
    );
    let mut key = HKEY::default();
    let mut disp = REG_CREATE_KEY_DISPOSITION(0);
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path.as_str()),
            None,
            None,
            REG_OPTION_VOLATILE,
            KEY_READ,
            None,
            &mut key,
            Some(&mut disp),
        )
    };
    if r != ERROR_SUCCESS {
        tracing::warn!(
            "startup marker not written ({r:?}); ShellAppRuntime may run startup apps too"
        );
        return;
    }
    unsafe {
        let _ = RegCloseKey(key);
    }
    if disp == REG_CREATED_NEW_KEY {
        tracing::info!(
            session,
            "startup marker written; ShellAppRuntime won't run startup apps"
        );
    } else {
        tracing::info!(session, "startup marker already there");
    }
}

type SetWindowFn = unsafe extern "system" fn(HWND) -> i32;

fn user32_fn(name: windows::core::PCSTR) -> Option<SetWindowFn> {
    unsafe {
        let m = GetModuleHandleW(w!("user32.dll")).ok()?;
        GetProcAddress(m, name).map(|f| std::mem::transmute::<_, SetWindowFn>(f))
    }
}

/// Takes the shell's place once the main window exists: a plain black desktop
/// (unless ShellAppRuntime already made one), the task-manager window, hidden
/// minimized windows, the work area and the Bring back Explorer hotkey.
pub fn setup(main: HWND) {
    if shell_window().is_none() {
        match create_desktop() {
            Ok(h) => {
                DESKTOP.store(util::hwnd_to_isize(h), Ordering::Relaxed);
                let ok = user32_fn(s!("SetShellWindow")).is_some_and(|f| unsafe { f(h) } != 0);
                tracing::info!(ok, "Beckon's desktop is the shell window");
            }
            Err(e) => tracing::error!("could not create the desktop window: {e}"),
        }
    }
    if let Some(f) = user32_fn(s!("SetTaskmanWindow")) {
        unsafe {
            f(main);
        }
    }
    // Keys no app handled (volume, media) reach the shell through the shell hook.
    unsafe {
        let m = RegisterWindowMessageW(w!("SHELLHOOK"));
        let _ = ChangeWindowMessageFilterEx(main, m, MSGFLT_ALLOW, None);
        if RegisterShellHookWindow(main).as_bool() {
            SHELL_HOOK_MSG.store(m, Ordering::Relaxed);
        }
    }
    // Minimized windows go nowhere instead of piling up as title bars in a corner.
    hide_minimized();
    unsafe {
        if RegisterHotKey(
            Some(main),
            HOTKEY_EXPLORER,
            MOD_CONTROL | MOD_WIN | MOD_ALT | MOD_NOREPEAT,
            'E' as u32,
        )
        .is_err()
        {
            tracing::warn!("Ctrl+Win+Alt+E is taken; use Settings or `beckon --explorer`");
        }
    }
    crate::appbars::update_work_area();
}

/// Makes sure minimized windows are hidden (Explorer does this when it is the
/// shell). An Explorer that starts and exits while Beckon is the shell, as a
/// folder window or a stray shell, puts the default back on its way out, and
/// minimized windows then show as title bars in the bottom-left corner. Called
/// at setup and after window changes in shell mode; cheap when nothing is
/// wrong. Returns true if the setting had to be put back.
pub fn hide_minimized() -> bool {
    unsafe {
        let mut mm = MINIMIZEDMETRICS {
            cbSize: std::mem::size_of::<MINIMIZEDMETRICS>() as u32,
            ..Default::default()
        };
        let _ = SystemParametersInfoW(
            SPI_GETMINIMIZEDMETRICS,
            mm.cbSize,
            Some(&mut mm as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if mm.iArrange.0 & ARW_HIDE != 0 {
            return false;
        }
        mm.iArrange = MINIMIZEDMETRICS_ARRANGE(mm.iArrange.0 | ARW_HIDE);
        let _ = SystemParametersInfoW(
            SPI_SETMINIMIZEDMETRICS,
            mm.cbSize,
            Some(&mut mm as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        // Windows minimized meanwhile sit in the corner: move them away too.
        ArrangeIconicWindows(GetDesktopWindow());
    }
    tracing::info!("minimized windows were set to show again (Explorer?); hidden again");
    true
}

/// At sign-in as the shell: if the last two sign-ins never got Beckon ready,
/// start Explorer instead this time. Returns false when Explorer took over.
pub fn sign_in_check() -> bool {
    use crate::state::State;
    let st = State::load();
    if st.shell_unready_starts >= 2 {
        tracing::error!(
            starts = st.shell_unready_starts,
            "Beckon did not get ready as the shell twice in a row; starting Explorer"
        );
        State::change(|s| s.shell_unready_starts = 0);
        // Explorer now, then Beckon as a taskbar. This process holds no shell
        // window or instance lock yet, so the helper need not wait for it.
        if !spawn_self(&["--explorer-helper", "0", "1"]) {
            start_explorer();
        }
        crate::install::show_message(
            "Beckon could not start as your shell the last two times you signed in, so Explorer is your shell for this sign-in.\n\nBeckon will try again next time. To stop that, turn off Sign in to Beckon in Beckon's Settings > Sign-in and shell.",
        );
        return false;
    }
    State::change(|s| s.shell_unready_starts += 1);
    true
}

/// Tells Windows the shell is up, so the sign-in screen gives way and apps
/// that wait for the shell carry on.
pub fn signal_ready() {
    if crate::state::State::load().shell_unready_starts != 0 {
        crate::state::State::change(|s| s.shell_unready_starts = 0);
    }
    for name in [
        w!("Global\\msgina: ShellReadyEvent"),
        w!("msgina: ShellReadyEvent"),
        w!("Global\\ShellDesktopSwitchEvent"),
        w!("ShellDesktopSwitchEvent"),
    ] {
        unsafe {
            if let Ok(h) = OpenEventW(EVENT_MODIFY_STATE, false, name) {
                let _ = SetEvent(h);
                let _ = CloseHandle(h);
                tracing::info!("signalled {}", name.display());
            }
        }
    }
}

/// Removes Beckon's desktop so another shell can take the shell window.
pub fn teardown() {
    let h = DESKTOP.swap(0, Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = DestroyWindow(util::isize_to_hwnd(h));
        }
    }
}

/// The rectangle around all monitors.
pub fn virtual_screen() -> RECT {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        RECT {
            left: x,
            top: y,
            right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn fit_desktop(h: HWND) {
    let r = virtual_screen();
    unsafe {
        let _ = SetWindowPos(
            h,
            Some(HWND_BOTTOM),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_NOACTIVATE,
        );
    }
}

fn create_desktop() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(desktop_proc),
            hInstance: instance.into(),
            lpszClassName: w!("Progman"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(COLORREF(0)),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let r = virtual_screen();
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("Progman"),
            w!("Program Manager"),
            WS_POPUP | WS_CLIPCHILDREN,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let _ = ShowWindow(h, SW_SHOWNA);
        fit_desktop(h);
        Ok(h)
    }
}

unsafe extern "system" fn desktop_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGING => {
            // The desktop stays behind every window.
            let pos = &mut *(l.0 as *mut WINDOWPOS);
            pos.hwndInsertAfter = HWND_BOTTOM;
            pos.flags &= !SWP_NOZORDER;
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            fit_desktop(h);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(h, &mut ps);
            FillRect(
                dc,
                &ps.rcPaint,
                HBRUSH(
                    windows::Win32::Graphics::Gdi::GetStockObject(
                        windows::Win32::Graphics::Gdi::BLACK_BRUSH,
                    )
                    .0,
                ),
            );
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        // Alt+F4 on the desktop does nothing.
        WM_CLOSE => LRESULT(0),
        _ => DefWindowProcW(h, msg, w, l),
    }
}

// ---------- Handing back to Explorer ----------

/// A volatile key: it exists while Explorer has the shell back in a sign-in
/// that may have started with Beckon, and goes away at sign-out.
const HANDED_BACK: PCWSTR = w!("Software\\Beckon\\ExplorerThisSignIn");

/// Notes that Explorer is the shell for the rest of this sign-in.
fn set_handed_back() {
    let mut key = HKEY::default();
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            HANDED_BACK,
            None,
            None,
            REG_OPTION_VOLATILE,
            KEY_READ,
            None,
            &mut key,
            None,
        )
    };
    if r != ERROR_SUCCESS {
        tracing::warn!("could not note that Explorer has the shell back ({r:?})");
        return;
    }
    unsafe {
        let _ = RegCloseKey(key);
    }
}

/// Beckon takes the shell on purpose (Try now, or a restart as the shell).
pub fn clear_handed_back() {
    unsafe {
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, HANDED_BACK);
    }
}

fn handed_back() -> bool {
    let mut key = HKEY::default();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, HANDED_BACK, None, KEY_READ, &mut key) != ERROR_SUCCESS
        {
            return false;
        }
        let _ = RegCloseKey(key);
    }
    true
}

/// Windows started `beckon --shell`, but Explorer already has the shell back
/// in this sign-in: Windows restarts the sign-in shell when the shell window's
/// owner goes, also when that was Explorer crashing. Taking the shell again
/// would undo the hand-back, so only make sure Explorer is there. Returns true
/// if this process should exit.
pub fn yield_to_explorer() -> bool {
    if !handed_back() {
        return false;
    }
    tracing::info!("Explorer has the shell back in this sign-in; not taking it again");
    // Whoever handed the shell back may still be starting Explorer. A second
    // Explorer would only open a folder window.
    if !wait_until(Duration::from_secs(5), || {
        crate::taskbar::explorer_primary().is_some()
    }) {
        start_explorer();
    }
    true
}

/// Starts Explorer as the full shell. Ends ShellAppRuntime first, which would
/// otherwise own the shell window and make Explorer open only a folder.
/// Beckon's own desktop must be gone (other process, or after `teardown`).
pub fn start_explorer() -> bool {
    // Before ShellAppRuntime goes: Windows may start the sign-in shell again then.
    set_handed_back();
    for pid in pids_named("ShellAppRuntime.exe") {
        tracing::info!(pid, "ending ShellAppRuntime so Explorer can be the shell");
        end_process(pid, 3000);
    }
    let exe = windows_dir().join("explorer.exe");
    match std::process::Command::new(&exe).spawn() {
        Ok(_) => {
            tracing::info!("Explorer started");
            true
        }
        Err(e) => {
            tracing::error!("could not start Explorer: {e}");
            false
        }
    }
}

pub fn spawn_self(args: &[&str]) -> bool {
    match std::env::current_exe().map(|exe| {
        std::process::Command::new(exe)
            .args(args)
            .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
            .spawn()
    }) {
        Ok(Ok(_)) => true,
        Ok(Err(e)) | Err(e) => {
            tracing::error!("could not start Beckon {args:?}: {e}");
            false
        }
    }
}

/// Inside the running shell Beckon: start the helper that brings Explorer
/// back once this process is gone, then close. `restart` starts a normal
/// Beckon (taskbar replacement) next to Explorer afterwards.
pub fn leave(main: HWND, restart: bool) {
    if LEAVING.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::info!(restart, "handing the shell back to Explorer");
    let pid = std::process::id().to_string();
    if !spawn_self(&["--explorer-helper", &pid, if restart { "1" } else { "0" }]) {
        // No helper: bring Explorer back from here and keep running as a taskbar.
        LEAVING.store(false, Ordering::Relaxed);
        teardown();
        start_explorer();
        return;
    }
    unsafe {
        let _ = DestroyWindow(main);
    }
}

/// This process can't be the shell after all and is about to end: has the
/// helper bring Explorer back then.
pub fn give_back_after_exit() {
    let pid = std::process::id().to_string();
    if !spawn_self(&["--explorer-helper", &pid, "0"]) {
        teardown();
        start_explorer();
    }
}

/// `beckon --explorer-helper <pid> <restart>`: waits for the shell Beckon to
/// exit, starts Explorer, waits for its taskbar, then optionally starts Beckon.
pub fn explorer_helper(pid: u32, restart: bool) {
    unsafe {
        if pid == 0 {
            // Nothing to wait for (Beckon already gone).
        } else if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            if WaitForSingleObject(h, 15_000) != windows::Win32::Foundation::WAIT_OBJECT_0 {
                tracing::warn!("Beckon did not exit in 15 s; ending it");
                let _ = CloseHandle(h);
                end_process(pid, 3000);
            } else {
                let _ = CloseHandle(h);
            }
        }
    }
    if !start_explorer() {
        crate::install::show_message(
            "Beckon could not start Explorer. Press Ctrl+Shift+Esc, choose Run new task and type explorer.",
        );
        return;
    }
    let up = wait_until(Duration::from_secs(20), || {
        crate::taskbar::explorer_primary().is_some()
    });
    tracing::info!(up, "Explorer's taskbar is back");
    if restart {
        // Let Explorer settle before Beckon hides its taskbar again.
        std::thread::sleep(Duration::from_secs(2));
        spawn_self(&[]);
    }
}

/// `beckon --explorer`: asks a running shell Beckon to hand back to Explorer,
/// or starts Explorer straight away if no Beckon is running.
pub fn request_explorer() {
    match crate::app::find_running() {
        Some(h) => crate::util::post(h, WM_BECKON_SHELL_EXIT, 1, 0),
        None => {
            if crate::taskbar::primary().is_none() {
                start_explorer();
            }
        }
    }
}

/// `beckon --shell-now`: closes Explorer and runs Beckon as the shell until sign-out.
pub fn try_now() {
    // Not Beckon's own tray window, which has the same class name.
    if crate::taskbar::explorer_primary().is_none() {
        if crate::app::find_running().is_none() {
            spawn_self(&["--shell", "--session"]);
        }
        return;
    }
    let text = "Beckon will close Explorer and be your shell until you sign out.\n\n\
         Settings, Store apps, tray icons and notifications keep working. The desktop is plain black; Settings > Sign-in and shell can show your wallpaper and icons.\n\n\
         To get Explorer back: Ctrl+Win+Alt+E, Beckon's Settings (About), or sign out.\n\n\
         Close Explorer now?";
    let kind = crate::ask::Kind::CarefulQuestion;
    if !crate::ask::show("Beckon as shell", text, kind) {
        return;
    }
    // 1. Stop the taskbar Beckon (it puts Explorer's taskbar back on the way out).
    if crate::app::request_quit_quiet() {
        let gone = wait_until(Duration::from_secs(15), || {
            crate::app::find_running().is_none()
        });
        if !gone {
            crate::install::show_message("Beckon did not quit, so Explorer stays.");
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    // 2. Close Explorer the way its own "Exit Explorer" command does.
    let Some(tray) = crate::taskbar::explorer_primary() else {
        spawn_self(&["--shell", "--session"]);
        return;
    };
    let pid = crate::util::pid_of(tray);
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) };
    crate::util::post(tray, WM_EXIT_EXPLORER, 0, 0);
    if let Ok(h) = handle {
        unsafe {
            if WaitForSingleObject(h, 8000) != windows::Win32::Foundation::WAIT_OBJECT_0 {
                tracing::warn!("Explorer did not exit in 8 s; ending it");
                let _ = TerminateProcess(h, EXIT_NO_SHELL_RESTART);
                let _ = WaitForSingleObject(h, 3000);
            }
            let _ = CloseHandle(h);
        }
    }
    if crate::taskbar::explorer_primary().is_some() {
        crate::install::show_message("Explorer did not close, so it stays your shell.");
        spawn_self(&[]);
        return;
    }
    tracing::info!("Explorer closed; starting Beckon as the shell");
    // 3. Beckon as the shell. The startup apps already ran this sign-in.
    spawn_self(&["--shell", "--session"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_back_is_noted_until_beckon_takes_the_shell() {
        clear_handed_back();
        assert!(!handed_back());
        assert!(!yield_to_explorer());
        set_handed_back();
        set_handed_back();
        assert!(handed_back());
        clear_handed_back();
        assert!(!handed_back());
    }

    #[test]
    fn ended_processes_do_not_restart_the_shell() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        end_process(child.id(), 5000);
        assert_eq!(child.wait().unwrap().code(), Some(1));
    }
}
