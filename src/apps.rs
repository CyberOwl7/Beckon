//! Installed apps, read from the shell's Applications folder (shell:AppsFolder),
//! which lists desktop programs and Store apps alike, and from the Start
//! Menu's shortcuts, for apps that folder doesn't have (yet).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::EnhancedStorage::{PKEY_Link_Arguments, PKEY_Link_TargetParsingPath};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL, WM_APP};

use crate::appgroup::AppId;
use crate::startmenu::{self, Known, Link};

pub const WM_BECKON_APPS_READY: u32 = WM_APP + 8;

#[derive(Debug, Clone)]
pub struct App {
    pub name: String,
    /// What opens it: `shell:AppsFolder\<app id>`, or a shortcut's path.
    pub target: String,
    /// What tells its windows from others'.
    pub id: AppId,
}

static LOADED: Mutex<Option<Vec<App>>> = Mutex::new(None);

#[derive(Default)]
struct State {
    apps: Rc<Vec<App>>,
    loading: bool,
    loaded: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Starts loading the app list in the background (once). `notify` receives
/// WM_BECKON_APPS_READY when it is done.
pub fn ensure_loaded(notify: HWND) {
    let start = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let go = !s.loaded && !s.loading;
        s.loading |= go;
        go
    });
    if !start {
        return;
    }
    let target = notify.0 as isize;
    let _ = std::thread::Builder::new()
        .name("apps-index".into())
        .spawn(move || {
            let t = std::time::Instant::now();
            let apps = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let list = installed();
                CoUninitialize();
                list
            };
            tracing::info!(
                count = apps.len(),
                ms = t.elapsed().as_millis() as u64,
                "apps indexed"
            );
            *LOADED.lock().unwrap_or_else(|e| e.into_inner()) = Some(apps);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(target as *mut _)),
                    WM_BECKON_APPS_READY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
}

/// Moves a finished background load into the UI thread's list.
pub fn take_ready() {
    if let Some(apps) = LOADED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.apps = Rc::new(apps);
            s.loaded = true;
            s.loading = false;
        });
        // Apps used or opened under another name before the list was there.
        with(|apps| {
            crate::learn::rename(|k| {
                crate::rank::app_named(k, apps).map(|a| a.target.to_lowercase())
            })
        });
    }
}

/// Forget the list so the next menu open re-reads it (after installs or uninstalls).
pub fn invalidate() {
    STATE.with(|s| s.borrow_mut().loaded = false);
}

/// Looks at the list without copying it. `f` may call into the shell: a new
/// list that comes in meanwhile doesn't disturb it.
pub fn with<R>(f: impl FnOnce(&[App]) -> R) -> R {
    let apps = STATE.with(|s| s.borrow().apps.clone());
    f(&apps)
}

pub fn all() -> Vec<App> {
    with(<[App]>::to_vec)
}

pub(crate) unsafe fn take_pwstr(p: windows::core::PWSTR) -> String {
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

/// All apps: Windows' list, and those only the Start Menu's shortcuts have.
unsafe fn installed() -> Vec<App> {
    let listed = enumerate().unwrap_or_else(|e| {
        tracing::error!("could not list apps: {e}");
        Vec::new()
    });
    let links = links_of(&listed);
    let mut known = Known::default();
    for ((app, _, _), link) in listed.iter().zip(&links) {
        known.add(&app.name, link);
    }
    let extra = startmenu::unlisted(&known);
    let extra = startmenu::apps(extra, &mut known);
    if !extra.is_empty() {
        tracing::info!(
            count = extra.len(),
            "apps found only in the start menu folders"
        );
    }
    let mut out: Vec<App> = listed
        .into_iter()
        .zip(&links)
        // Windows keeps listing an app whose uninstaller left its shortcut.
        .filter(|((app, _, _), link)| !is_noise(&app.name) && !startmenu::is_gone(&link.target))
        .map(|((app, _, _), link)| App {
            id: crate::appgroup::of_link(&app.target, link),
            ..app
        })
        .chain(extra)
        .collect();
    out.sort_by_key(|a| a.name.to_lowercase());
    out.dedup_by(|a, b| a.name == b.name && a.target == b.target);
    out
}

/// What each of Windows' apps starts. Asking takes a while for a few hundred
/// apps and the list is read on every menu open, so answers are kept.
unsafe fn links_of(listed: &[(App, String, IShellItem)]) -> Vec<Link> {
    static KEPT: Mutex<Option<HashMap<String, Link>>> = Mutex::new(None);
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    let mut old = kept.take().unwrap_or_default();
    let links: Vec<Link> = listed
        .iter()
        .map(|(_, id, item)| {
            old.remove(id)
                // An update may have moved the program.
                .filter(|kept| !startmenu::is_gone(&kept.target))
                .unwrap_or_else(|| link_of(id, item))
        })
        .collect();
    let ids = listed.iter().map(|(_, id, _)| id.clone());
    *kept = Some(ids.zip(links.iter().cloned()).collect());
    links
}

unsafe fn link_of(id: &str, item: &IShellItem) -> Link {
    let text = |key| {
        item.cast::<IShellItem2>()
            .and_then(|i| i.GetString(key))
            .map(|p| take_pwstr(p))
            .unwrap_or_default()
    };
    Link {
        target: text(&PKEY_Link_TargetParsingPath),
        args: text(&PKEY_Link_Arguments),
        aumid: id.to_string(),
    }
}

/// Entries Windows lists that aren't apps to start.
fn is_noise(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("uninstall") || lower.contains("readme") || lower.ends_with(" help")
}

/// Everything in shell:AppsFolder, with its name in there (an AppUserModelID
/// or a path).
unsafe fn enumerate() -> windows::core::Result<Vec<(App, String, IShellItem)>> {
    let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
    let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
    let mut out = Vec::new();
    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0u32;
        if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else { break };
        let name = item
            .GetDisplayName(SIGDN_NORMALDISPLAY)
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        let id = item
            .GetDisplayName(SIGDN_PARENTRELATIVEPARSING)
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        if name.is_empty() || id.is_empty() {
            continue;
        }
        let target = crate::pins::app_target(&id);
        let app = App {
            name,
            target,
            id: AppId::default(), // from its link, later
        };
        out.push((app, id, item));
    }
    Ok(out)
}

/// Starts an app through the shell, so Store and desktop apps work the same way.
pub fn launch(app: &App) {
    crate::learn::opened(&app.target);
    let target = app.target.clone();
    let name = app.name.clone();
    crate::startwin::user_launched(&target, "");
    on_launcher(move || {
        if let Err(e) = shell_open(&target, "") {
            tracing::error!(app = %name, "launch failed: {e}");
        }
    });
}

/// Opens a file, folder or URI with its default handler.
pub fn open(target: &str) {
    run(target, "");
}

/// Starts `file` with command-line `args` (e.g. "control.exe", "mmsys.cpl,,1").
/// Returns at once: the shell is asked on the launcher thread.
pub fn run(file: &str, args: &str) {
    crate::startwin::user_launched(file, args);
    let (file, args) = (file.to_string(), args.to_string());
    on_launcher(move || run_now(&file, &args));
}

/// `run` on the calling thread (for code already off the UI thread).
pub fn run_now(file: &str, args: &str) {
    if let Err(e) = shell_open(file, args) {
        tracing::error!(file, args, "open failed: {e}");
    }
}

/// Runs `job` (something that asks the shell to open or start a thing) on
/// the launcher thread, in the order asked. The shell can take seconds over
/// it (an unplugged network drive, a sleeping disk, a virus scan, a UAC
/// prompt), and the UI thread also runs the mouse and keyboard hooks, so it
/// must not wait for that.
pub fn on_launcher(job: impl FnOnce() + Send + 'static) {
    launcher::run(Box::new(job));
}

mod launcher {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE};
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
        MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    };

    type Job = Box<dyn FnOnce() + Send + 'static>;

    /// A launch that has kept the thread this long is taken to be stuck in
    /// Windows; the next one gets a fresh thread instead of waiting behind it.
    const STUCK_MS: u64 = 3000;

    /// The thread's wake-up event; closed when the last holder lets go.
    struct Wake(isize);

    impl Wake {
        fn set(&self) {
            unsafe {
                let _ = SetEvent(HANDLE(self.0 as *mut _));
            }
        }
    }

    impl Drop for Wake {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut _));
            }
        }
    }

    struct Thread {
        wake: Arc<Wake>,
        /// When the job it is on began (tick count), 0 between jobs.
        busy_since: Arc<AtomicU64>,
        /// Replaced or ended: it takes no more jobs.
        retired: Arc<AtomicBool>,
    }

    static JOBS: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
    static THREAD: Mutex<Option<Thread>> = Mutex::new(None);

    fn tick() -> u64 {
        unsafe { GetTickCount64() }
    }

    /// `%APPDATA%\Beckon\launch-direct`: with this file there, everything is
    /// opened on the calling thread as it was before the launcher thread
    /// existed (a way back without a new build, should launching misbehave).
    fn direct() -> bool {
        crate::paths::config_dir().join("launch-direct").exists()
    }

    pub fn run(job: Job) {
        if direct() {
            job();
            return;
        }
        let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
        drop_stuck(&mut thread);
        if thread.is_none() {
            *thread = start();
        }
        match thread.as_ref() {
            Some(t) => {
                let waits = {
                    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
                    jobs.push_back(job);
                    jobs.len() > 1 || t.busy_since.load(Ordering::Acquire) != 0
                };
                t.wake.set();
                if waits {
                    watch();
                }
            }
            None => {
                // No thread to be had: here, as it always was.
                drop(thread);
                job();
            }
        }
    }

    /// Lets go of the thread when it ended, or when its launch is stuck. It
    /// ends by itself once its job returns; jobs still queued go to the next.
    fn drop_stuck(thread: &mut Option<Thread>) {
        let Some(t) = thread.as_ref() else { return };
        let since = t.busy_since.load(Ordering::Acquire);
        let stuck = since != 0 && tick().saturating_sub(since) > STUCK_MS;
        if stuck {
            tracing::warn!("a launch is still waiting on Windows; using a new thread for the next");
        }
        if stuck || t.retired.load(Ordering::Acquire) {
            t.retired.store(true, Ordering::Release);
            t.wake.set();
            *thread = None;
        }
    }

    /// A job was queued behind another: until the queue is empty, looks twice
    /// a second whether the one in front is stuck, and then gives the queue a
    /// fresh thread. One such watcher at a time. Call with THREAD locked: the
    /// watcher only ends while it holds that lock.
    fn watch() {
        static WATCHING: AtomicBool = AtomicBool::new(false);
        if WATCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("beckon-launch-watch".into())
            .spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
                if JOBS.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    WATCHING.store(false, Ordering::Release);
                    return;
                }
                drop_stuck(&mut thread);
                if thread.is_none() {
                    *thread = start();
                    if let Some(t) = thread.as_ref() {
                        t.wake.set();
                    }
                }
            });
        if spawned.is_err() {
            WATCHING.store(false, Ordering::Release);
        }
    }

    fn start() -> Option<Thread> {
        // Auto-reset, not signaled.
        let event = unsafe { CreateEventW(None, false, false, None) }.ok()?;
        let t = Thread {
            wake: Arc::new(Wake(event.0 as isize)),
            busy_since: Arc::new(AtomicU64::new(0)),
            retired: Arc::new(AtomicBool::new(false)),
        };
        let (wake, busy_since, retired) = (t.wake.clone(), t.busy_since.clone(), t.retired.clone());
        std::thread::Builder::new()
            .name("beckon-launch".into())
            .spawn(move || serve(&wake, &busy_since, &retired))
            .map_err(|e| tracing::error!("could not start the launcher thread: {e}"))
            .ok()?;
        Some(t)
    }

    /// The thread: a single-threaded COM apartment that pumps messages
    /// between jobs, like the UI thread these calls used to run on, so the
    /// shell behaves the same (it finishes some launches with messages to
    /// the calling thread).
    fn serve(wake: &Wake, busy_since: &AtomicU64, retired: &AtomicBool) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let handles = [HANDLE(wake.0 as *mut _)];
        loop {
            let r = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if r == windows::Win32::Foundation::WAIT_FAILED {
                tracing::error!("launcher thread: wait failed; ending it");
                retired.store(true, Ordering::Release);
                return;
            }
            loop {
                if retired.load(Ordering::Acquire) {
                    return;
                }
                let job = {
                    let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(job) = jobs.pop_front() else { break };
                    // Under the lock: `run` then sees either the job or this.
                    busy_since.store(tick().max(1), Ordering::Release);
                    job
                };
                job();
                busy_since.store(0, Ordering::Release);
            }
        }
    }
}

/// Opens `target` on the calling thread (for code already on the launcher).
pub fn open_now(target: &str) -> windows::core::Result<()> {
    shell_open(target, "")
}

/// The folder a program given by its full path starts in: its own, as from
/// Explorer. Portable programs look for their files there. None leaves it to
/// the shell (shortcuts name their own; other items have none).
fn start_dir(file: &str) -> Option<&std::path::Path> {
    let path = std::path::Path::new(file.trim_matches('"'));
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    let program = matches!(ext.as_str(), "exe" | "com" | "bat" | "cmd");
    path.parent().filter(|_| program && path.is_absolute())
}

/// Opens `file` through the shell with Windows' error pop-up off. Beckon runs
/// with package identity (for notifications), which every process it starts
/// inherits, and Windows refuses to elevate such a process: admin tools like
/// eventvwr.msc (mmc.exe) then fail with "access denied". On that failure the
/// launch is handed to a helper started outside the package, which opens it
/// the way Explorer would, UAC prompt included.
fn shell_open(file: &str, args: &str) -> windows::core::Result<()> {
    let verb = HSTRING::from("open");
    let hfile = HSTRING::from(file);
    let hargs = HSTRING::from(args);
    let hdir = start_dir(file).map(|d| HSTRING::from(d.as_os_str()));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: windows::core::PCWSTR(verb.as_ptr()),
        lpFile: windows::core::PCWSTR(hfile.as_ptr()),
        lpParameters: if args.is_empty() {
            windows::core::PCWSTR::null()
        } else {
            windows::core::PCWSTR(hargs.as_ptr())
        },
        lpDirectory: hdir.as_ref().map_or(windows::core::PCWSTR::null(), |d| {
            windows::core::PCWSTR(d.as_ptr())
        }),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let Err(e) = (unsafe { ShellExecuteExW(&mut info) }) else {
        return Ok(());
    };
    if !needs_unpackaged(&e, info.hInstApp.0 as isize) {
        return Err(e);
    }
    tracing::info!(
        file,
        args,
        "shell open refused ({e}); retrying outside the package"
    );
    open_unpackaged(file, args).map_err(|e2| {
        tracing::error!(file, "unpackaged open failed too: {e2}");
        e
    })
}

/// Whether a failed shell open looks like Windows refusing to elevate from
/// inside Beckon's package (rather than a missing file or a cancelled UAC).
fn needs_unpackaged(e: &windows::core::Error, inst: isize) -> bool {
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ELEVATION_REQUIRED};
    const SE_ERR_ACCESSDENIED: isize = 5;
    e.code() == ERROR_ACCESS_DENIED.to_hresult()
        || e.code() == ERROR_ELEVATION_REQUIRED.to_hresult()
        || inst == SE_ERR_ACCESSDENIED
}

/// The command line for the helper: rundll32 runs ShellExecute on its first
/// token (quoted if it has spaces) with the rest as parameters.
fn helper_command(rundll32: &str, file: &str, args: &str) -> String {
    let file = if file.contains(' ') && !file.starts_with('"') {
        format!("\"{file}\"")
    } else {
        file.to_string()
    };
    let mut line = format!("\"{rundll32}\" shell32.dll,ShellExec_RunDLL {file}");
    if !args.is_empty() {
        line.push(' ');
        line.push_str(args);
    }
    line
}

/// Starts rundll32's ShellExec_RunDLL outside Beckon's package, so what it
/// opens runs without Beckon's package identity.
fn open_unpackaged(file: &str, args: &str) -> windows::core::Result<()> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let line = helper_command(&format!(r"{root}\System32\rundll32.exe"), file, args);
    let process = spawn_outside_package(&line, start_dir(file))?;
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(process);
    }
    tracing::info!(%line, "opened outside the package");
    Ok(())
}

/// Starts a command line with the desktop-app breakaway policy, so the process
/// and everything it starts run without Beckon's package identity. `dir` is
/// its folder (the user's own without one). The caller closes the handle.
pub fn spawn_outside_package(
    line: &str,
    dir: Option<&std::path::Path>,
) -> windows::core::Result<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::*;
    // PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE | _OVERRIDE:
    // the child runs outside the package, and so do its own children.
    const BREAKAWAY: u32 = 0x01 | 0x04;
    let mut cmd: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    let dir = match dir {
        Some(d) => HSTRING::from(d.as_os_str()),
        None => HSTRING::from(std::env::var("USERPROFILE").unwrap_or_default()),
    };
    let dir = if dir.is_empty() {
        windows::core::PCWSTR::null()
    } else {
        windows::core::PCWSTR(dir.as_ptr())
    };
    unsafe {
        let mut size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        // Pointer-aligned storage: the list holds pointers.
        let mut buf = vec![0usize; size.max(64).div_ceil(std::mem::size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr() as *mut _);
        let with_policy = InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)
            .and_then(|()| {
                UpdateProcThreadAttribute(
                    list,
                    0,
                    PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY as usize,
                    Some(&BREAKAWAY as *const u32 as *const _),
                    std::mem::size_of::<u32>(),
                    None,
                    None,
                )
                .inspect_err(|_| DeleteProcThreadAttributeList(list))
            })
            .is_ok();
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        let mut flags = PROCESS_CREATION_FLAGS(0);
        if with_policy {
            si.lpAttributeList = list;
            flags |= EXTENDED_STARTUPINFO_PRESENT;
        }
        let mut pi = PROCESS_INFORMATION::default();
        let mut r = CreateProcessW(
            windows::core::PCWSTR::null(),
            Some(windows::core::PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            None,
            dir,
            &si.StartupInfo,
            &mut pi,
        );
        if r.is_err() && with_policy {
            // Not inside a desktop-app container: the policy is refused, but a
            // fresh plain process is the best we can do then.
            tracing::warn!("breakaway policy refused: {:?}; plain retry", r);
            r = CreateProcessW(
                windows::core::PCWSTR::null(),
                Some(windows::core::PWSTR(cmd.as_mut_ptr())),
                None,
                None,
                false,
                PROCESS_CREATION_FLAGS(0),
                None,
                dir,
                &si.StartupInfo,
                &mut pi,
            );
        }
        if with_policy {
            DeleteProcThreadAttributeList(list);
        }
        r?;
        let _ = CloseHandle(pi.hThread);
        Ok(pi.hProcess)
    }
}

#[cfg(test)]
mod helper_tests {
    use super::{helper_command, start_dir};

    #[test]
    fn helper_quotes_paths_with_spaces() {
        let r = r"C:\Windows\System32\rundll32.exe";
        assert_eq!(
            helper_command(r, "eventvwr.msc", ""),
            r#""C:\Windows\System32\rundll32.exe" shell32.dll,ShellExec_RunDLL eventvwr.msc"#
        );
        assert_eq!(
            helper_command(r, r"C:\Program Files\x.exe", "-a b"),
            r#""C:\Windows\System32\rundll32.exe" shell32.dll,ShellExec_RunDLL "C:\Program Files\x.exe" -a b"#
        );
    }

    #[test]
    fn programs_start_in_their_own_folder() {
        let dir = |f: &str| start_dir(f).map(|d| d.display().to_string());
        assert_eq!(dir(r"C:\Games\X\x.EXE").as_deref(), Some(r"C:\Games\X"));
        assert_eq!(dir(r#""D:\tool.exe""#).as_deref(), Some(r"D:\"));
        assert_eq!(
            dir(r"\\nas\apps\a\run.bat").as_deref(),
            Some(r"\\nas\apps\a")
        );
        for other in [
            "control.exe",
            r"C:\x\Tool.lnk",
            r"C:\x\notes.txt",
            r"shell:AppsFolder\{6D809377-6AF0-444B-8957-A3773F02200E}\Steam\steam.exe",
            "https://example.com/a.exe",
        ] {
            assert_eq!(dir(other), None, "{other}");
        }
    }
}
