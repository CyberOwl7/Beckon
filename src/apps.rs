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
    let target = HSTRING::from(format!("shell:AppsFolder\\{}", app.id));
    let r = unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &target,
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if (r.0 as isize) <= 32 {
        tracing::error!(app = %app.name, code = r.0 as isize, "launch failed");
    }
}

/// Opens a file, folder or URI with its default handler.
pub fn open(target: &str) {
    run(target, "");
}

/// Starts `file` with command-line `args` (e.g. "control.exe", "mmsys.cpl,,1").
pub fn run(file: &str, args: &str) {
    let params = HSTRING::from(args);
    let r = unsafe {
        ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from(file),
            if args.is_empty() {
                windows::core::PCWSTR::null()
            } else {
                windows::core::PCWSTR(params.as_ptr())
            },
            None,
            SW_SHOWNORMAL,
        )
    };
    if (r.0 as isize) <= 32 {
        tracing::error!(file, args, code = r.0 as isize, "open failed");
    }
}
