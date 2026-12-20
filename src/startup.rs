//! Startup apps, for when Beckon is the shell. Explorer normally starts these
//! once per sign-in; without Explorer nobody would.
//!
//! In Explorer's order: the Run keys of the machine (64- and 32-bit) and the
//! account, the account's RunOnce key (each entry removed as it runs), both
//! Startup folders, then Store apps' startup tasks. Entries turned off in Task
//! Manager's Startup apps page or Settings are skipped.

use std::path::PathBuf;

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_ONCE: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
const RUN_32: &str = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";
const TASKS: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\SystemAppData";
/// A volatile key: it exists from the first run until the account signs out.
const MARKER: &str = r"Software\Beckon\StartupRanThisSignIn";

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> Option<Key> {
    let mut h = HKEY::default();
    let r = unsafe { RegOpenKeyExW(root, &HSTRING::from(path), None, access, &mut h) };
    (r == ERROR_SUCCESS).then_some(Key(h))
}

/// Every value of a key as (name, type, raw bytes).
fn values(k: &Key) -> Vec<(String, REG_VALUE_TYPE, Vec<u8>)> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut name_len = name.len() as u32;
        let mut kind = REG_VALUE_TYPE(0);
        let mut data = vec![0u8; 8192];
        let mut data_len = data.len() as u32;
        let r = unsafe {
            RegEnumValueW(
                k.0,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind.0),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if r != ERROR_SUCCESS {
            if r == WIN32_ERROR(234) {
                continue; // ERROR_MORE_DATA: a value too long for a command line
            }
            break;
        }
        data.truncate(data_len as usize);
        out.push((
            String::from_utf16_lossy(&name[..name_len as usize]),
            kind,
            data,
        ));
    }
    out
}

fn subkeys(k: &Key) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 512];
        let mut len = name.len() as u32;
        let r = unsafe {
            RegEnumKeyExW(
                k.0,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if r != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    out
}

fn as_string(data: &[u8]) -> String {
    let wide: Vec<u16> = data
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&wide)
}

fn expand(s: &str) -> String {
    let src = HSTRING::from(s);
    let mut buf = vec![0u16; 4096];
    let n = unsafe { ExpandEnvironmentStringsW(&src, Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return s.to_string();
    }
    String::from_utf16_lossy(&buf[..n.saturating_sub(1)])
}

fn dword(k: &Key, name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            k.0,
            PCWSTR::null(),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    (r == ERROR_SUCCESS).then_some(v)
}

/// Task Manager's on/off switch: StartupApproved\<list> holds a binary value
/// per entry whose first byte is even when on and odd when off.
fn turned_off(list: &str, name: &str) -> bool {
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .any(|root| {
            open(root, &format!(r"{APPROVED}\{list}"), KEY_READ)
                .map(|k| {
                    values(&k).into_iter().any(|(n, _, d)| {
                        n.eq_ignore_ascii_case(name) && d.first().is_some_and(|b| b & 1 == 1)
                    })
                })
                .unwrap_or(false)
        })
}

/// Starts a Run-key command line the way Windows does: CreateProcess, which
/// also copes with unquoted paths that contain spaces.
fn run_command(line: &str) {
    let line = expand(line.trim());
    if line.is_empty() {
        return;
    }
    let mut cmd: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    let si = windows::Win32::System::Threading::STARTUPINFOW {
        cb: std::mem::size_of::<windows::Win32::System::Threading::STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = windows::Win32::System::Threading::PROCESS_INFORMATION::default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let dir = HSTRING::from(home.as_str());
    let ok = unsafe {
        windows::Win32::System::Threading::CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            windows::Win32::System::Threading::PROCESS_CREATION_FLAGS(0),
            None,
            if home.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(dir.as_ptr())
            },
            &si,
            &mut pi,
        )
    };
    match ok {
        Ok(()) => unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(pi.hThread);
            let _ = windows::Win32::Foundation::CloseHandle(pi.hProcess);
            tracing::info!(%line, "startup app started");
        },
        Err(e) => {
            // Some entries are documents or URLs rather than programs.
            tracing::warn!(%line, "CreateProcess failed ({e}); trying the shell");
            crate::apps::open(&line);
        }
    }
}

fn run_key(root: HKEY, path: &str, list: &str) {
    let Some(k) = open(root, path, KEY_READ) else {
        return;
    };
    for (name, kind, data) in values(&k) {
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            continue;
        }
        if name.eq_ignore_ascii_case("Beckon") {
            continue; // that is us, already running as the shell
        }
        if turned_off(list, &name) {
            tracing::info!(%name, "startup entry turned off; skipped");
            continue;
        }
        run_command(&as_string(&data));
    }
}

/// The account's RunOnce: an entry is removed before it runs, or after it for
/// names that start with "!".
fn run_once() {
    let Some(k) = open(HKEY_CURRENT_USER, RUN_ONCE, KEY_READ | KEY_SET_VALUE) else {
        return;
    };
    for (name, kind, data) in values(&k) {
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            continue;
        }
        let after = name.starts_with('!');
        let delete = || unsafe {
            let _ = RegDeleteValueW(k.0, &HSTRING::from(name.as_str()));
        };
        if !after {
            delete();
        }
        run_command(&as_string(&data));
        if after {
            delete();
        }
    }
}

fn startup_folders() -> Vec<(PathBuf, &'static str)> {
    let mut out = Vec::new();
    if let Some(a) = std::env::var_os("APPDATA") {
        out.push((
            PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup"),
            "StartupFolder",
        ));
    }
    if let Some(p) = std::env::var_os("ProgramData") {
        out.push((
            PathBuf::from(p).join(r"Microsoft\Windows\Start Menu\Programs\StartUp"),
            "StartupFolder",
        ));
    }
    out
}

fn run_folders() {
    for (dir, list) in startup_folders() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case("desktop.ini") || e.path().is_dir() {
                continue;
            }
            if turned_off(list, &name) {
                tracing::info!(%name, "startup item turned off; skipped");
                continue;
            }
            tracing::info!(%name, "startup item opened");
            crate::apps::open(&e.path().to_string_lossy());
        }
    }
}

/// Installed folder of a package family (the first installed version).
fn package_dir(family: &str) -> Option<PathBuf> {
    let fam = HSTRING::from(family);
    let mut count = 0u32;
    let mut buf_len = 0u32;
    unsafe {
        let _ = GetPackagesByPackageFamily(&fam, &mut count, None, &mut buf_len, None);
        if count == 0 {
            return None;
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; buf_len as usize];
        if GetPackagesByPackageFamily(
            &fam,
            &mut count,
            Some(names.as_mut_ptr()),
            &mut buf_len,
            Some(PWSTR(buf.as_mut_ptr())),
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let full = names.first()?;
        let mut len = 0u32;
        let _ = GetPackagePathByFullName(PCWSTR(full.0), &mut len, None);
        let mut path = vec![0u16; len as usize];
        if GetPackagePathByFullName(PCWSTR(full.0), &mut len, Some(PWSTR(path.as_mut_ptr())))
            != ERROR_SUCCESS
        {
            return None;
        }
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some(PathBuf::from(String::from_utf16_lossy(&path[..end])))
    }
}

/// The Application Id in `manifest` that holds the startup task `task_id`.
fn app_for_task(manifest: &str, task_id: &str) -> Option<String> {
    let at = manifest.find(&format!("TaskId=\"{task_id}\""))?;
    let app_start = manifest[..at].rfind("<Application ")?;
    let tag = &manifest[app_start..];
    let id_at = tag.find(" Id=\"")? + 5;
    let id_end = tag[id_at..].find('"')? + id_at;
    Some(tag[id_at..id_end].to_string())
}

/// Store apps' startup tasks ("Startup" switches for packaged apps).
/// State 2 = on, 4 = on by policy.
fn run_tasks() {
    let Some(root) = open(HKEY_CURRENT_USER, TASKS, KEY_READ) else {
        return;
    };
    for family in subkeys(&root) {
        let Some(fk) = open(HKEY_CURRENT_USER, &format!(r"{TASKS}\{family}"), KEY_READ) else {
            continue;
        };
        for task in subkeys(&fk) {
            let Some(tk) = open(
                HKEY_CURRENT_USER,
                &format!(r"{TASKS}\{family}\{task}"),
                KEY_READ,
            ) else {
                continue;
            };
            if !matches!(dword(&tk, "State"), Some(2) | Some(4)) {
                continue;
            }
            let Some(dir) = package_dir(&family) else {
                continue;
            };
            let Ok(manifest) = std::fs::read_to_string(dir.join("AppxManifest.xml")) else {
                continue;
            };
            if let Some(app) = app_for_task(&manifest, &task) {
                tracing::info!(%family, %task, "startup task started");
                crate::apps::open(&format!("shell:AppsFolder\\{family}!{app}"));
            }
        }
    }
}

/// True the first time it is called in this sign-in.
fn first_in_sign_in() -> bool {
    let mut h = HKEY::default();
    let mut disp = REG_CREATE_KEY_DISPOSITION(0);
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(MARKER),
            None,
            None,
            REG_OPTION_VOLATILE,
            KEY_READ,
            None,
            &mut h,
            Some(&mut disp),
        )
    };
    if r != ERROR_SUCCESS {
        return true;
    }
    let _ = Key(h);
    disp == REG_CREATED_NEW_KEY
}

/// Runs the startup apps once per sign-in, on a background thread.
pub fn run_once_per_sign_in() {
    if !first_in_sign_in() {
        tracing::info!("startup apps already ran this sign-in");
        return;
    }
    std::thread::Builder::new()
        .name("startup-apps".into())
        .spawn(|| {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
                );
            }
            // Let the shell settle (tray window, desktop) first, as Explorer does.
            std::thread::sleep(std::time::Duration::from_secs(2));
            tracing::info!("running startup apps");
            run_key(HKEY_LOCAL_MACHINE, RUN, "Run");
            run_key(HKEY_LOCAL_MACHINE, RUN_32, "Run32");
            run_key(HKEY_CURRENT_USER, RUN, "Run");
            run_once();
            run_folders();
            run_tasks();
            tracing::info!("startup apps done");
        })
        .ok();
}
