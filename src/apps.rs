//! Installed apps, read from the shell's Applications folder (shell:AppsFolder),
//! which lists desktop programs and Store apps alike.

use std::cell::RefCell;
use std::sync::Mutex;

use windows::core::HSTRING;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL, WM_APP};

pub const WM_BECKON_APPS_READY: u32 = WM_APP + 8;

#[derive(Debug, Clone)]
pub struct App {
    pub name: String,
    /// Parsing name inside shell:AppsFolder (an AppUserModelID or a path).
    pub id: String,
}

static LOADED: Mutex<Option<Vec<App>>> = Mutex::new(None);

#[derive(Default)]
struct State {
    apps: Vec<App>,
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
                let list = enumerate().unwrap_or_else(|e| {
                    tracing::error!("could not list apps: {e}");
                    Vec::new()
                });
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
            s.apps = apps;
            s.loaded = true;
            s.loading = false;
        });
    }
}

/// Forget the list so the next menu open re-reads it (after installs or uninstalls).
pub fn invalidate() {
    STATE.with(|s| s.borrow_mut().loaded = false);
}

pub fn all() -> Vec<App> {
    STATE.with(|s| s.borrow().apps.clone())
}

unsafe fn take_pwstr(p: windows::core::PWSTR) -> String {
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

unsafe fn enumerate() -> windows::core::Result<Vec<App>> {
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
        let lower = name.to_lowercase();
        if lower.starts_with("uninstall") || lower.contains("readme") || lower.ends_with(" help") {
            continue;
        }
        out.push(App { name, id });
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out.dedup_by(|a, b| a.name == b.name && a.id == b.id);
    Ok(out)
}

/// Starts an app through the shell, so Store and desktop apps work the same way.
pub fn launch(app: &App) {
    let target = format!("shell:AppsFolder\\{}", app.id);
    if let Err(e) = shell_open(&target, "") {
        tracing::error!(app = %app.name, "launch failed: {e}");
    }
}

/// Opens a file, folder or URI with its default handler.
pub fn open(target: &str) {
    run(target, "");
}

/// Starts `file` with command-line `args` (e.g. "control.exe", "mmsys.cpl,,1").
pub fn run(file: &str, args: &str) {
    if let Err(e) = shell_open(file, args) {
        tracing::error!(file, args, "open failed: {e}");
    }
}

/// Opens `file` through the shell with Windows' error pop-up off.
///
/// Beckon runs with package identity (for notifications), and every process
/// it starts directly would inherit it. An app running inside Beckon's package
/// gets that package's view of per-app storage (WebView2 and WinRT credential
/// stores, for one), so it can look signed out; Windows also refuses to
/// elevate it. So with identity, every launch goes through a helper started
/// outside the package, which opens it the way Explorer would.
fn shell_open(file: &str, args: &str) -> windows::core::Result<()> {
    if crate::notify::has_identity() {
        match open_unpackaged(file, args) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!(file, "unpackaged open failed ({e}); opening directly"),
        }
    }
    let verb = HSTRING::from("open");
    let hfile = HSTRING::from(file);
    let hargs = HSTRING::from(args);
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

/// Starts rundll32's ShellExec_RunDLL outside Beckon's package, so it (and
/// what it opens) runs without Beckon's package identity.
fn open_unpackaged(file: &str, args: &str) -> windows::core::Result<()> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let line = helper_command(&format!(r"{root}\System32\rundll32.exe"), file, args);
    spawn_outside_package(&line)?;
    tracing::info!(%line, "opened outside the package");
    Ok(())
}

/// Starts command line `line` in the user's profile folder with the
/// desktop-app breakaway policy, so the process (and its own children) runs
/// without Beckon's package identity. Outside a package the policy is
/// refused, and a plain CreateProcess is used.
pub fn spawn_outside_package(line: &str) -> windows::core::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::*;
    use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
    // PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE | _OVERRIDE:
    // the child runs outside the package, and so do its own children.
    const BREAKAWAY: u32 = 0x01 | 0x04;
    let mut cmd: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let dir = HSTRING::from(home.as_str());
    let dir = if home.is_empty() {
        windows::core::PCWSTR::null()
    } else {
        windows::core::PCWSTR(dir.as_ptr())
    };
    unsafe {
        // The app is opened by a helper, not by us: let it take the foreground
        // as a direct launch would.
        let _ = AllowSetForegroundWindow(ASFW_ANY);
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
            si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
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
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

#[cfg(test)]
mod helper_tests {
    use super::helper_command;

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
}
