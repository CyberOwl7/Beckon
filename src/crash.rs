//! Last-chance handlers: put the taskbar back before the process dies, and
//! leave evidence behind.
//!
//! Every crash writes one line to `logs\crashes.log` straight away (the normal
//! log goes through a background writer that dies with the process, so its
//! last lines can be lost). A crash also leaves a small minidump in
//! `%LOCALAPPDATA%\Beckon\crashes` (the newest few are kept); a panic also
//! logs its stack as module+offset lines, to look up in the build's PDB.
//!
//! A panic on any thread ends the process: a half-dead Beckon (a worker gone,
//! the stock taskbar back on top of the bar) is worse than the guard's clean
//! restart. It ends with `TerminateProcess`, not `abort`: abort is a fail-fast
//! that hands the process to Windows Error Reporting, which can spend many
//! seconds writing a full dump while the frozen shell holds up the tray, every
//! program talking to it, and the guard's restart.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_NONE,
};
use windows::Win32::System::Diagnostics::Debug::{
    RtlCaptureStackBackTrace, SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS, MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GetProcAddress, LoadLibraryExW,
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, TerminateProcess,
};

static RESTORING: AtomicBool = AtomicBool::new(false);
static DUMPING: AtomicBool = AtomicBool::new(false);

/// How many minidumps to keep.
const KEEP_DUMPS: usize = 3;
const STACK_OVERFLOW: i32 = 0xC000_00FD_u32 as i32;
/// Exit code of a process ended by a panic (the guard goes by the saved
/// clean-exit flag, not this; it is for Task Manager and event logs).
const PANIC_EXIT: u32 = 0xBEC1;
/// Most stack frames a panic logs.
const PANIC_FRAMES: usize = 48;

fn restore_once() {
    if !RESTORING.swap(true, Ordering::SeqCst) {
        crate::taskbar::restore_from_disk();
    }
}

/// `%LOCALAPPDATA%\Beckon\crashes`.
fn dump_dir() -> std::path::PathBuf {
    crate::paths::data_dir().join("crashes")
}

/// Appends one line to `logs\crashes.log`, synchronously.
fn record(line: &str) {
    let dir = crate::paths::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("crashes.log"))
    {
        let _ = writeln!(
            f,
            "{} pid={} version={} {line}",
            utc_now(),
            std::process::id(),
            env!("CARGO_PKG_VERSION"),
        );
    }
}

/// "2026-12-19T02:10:00Z".
fn utc_now() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTime() };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// "beckon.exe+0x1a2b3c" for a code address, or the bare address.
fn locate(addr: usize) -> String {
    match module_at(addr) {
        Some((name, base)) => format!("{name}+{:#x}", addr.wrapping_sub(base)),
        None => format!("{addr:#x}"),
    }
}

/// File name and base address of the module holding code address `addr`.
pub(crate) fn module_at(addr: usize) -> Option<(String, usize)> {
    unsafe {
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(addr as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buf = [0u16; 260];
        let n = GetModuleFileNameW(Some(module), &mut buf) as usize;
        let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        let name = path.rsplit('\\').next().unwrap_or("?").to_string();
        Some((name, module.0 as usize))
    }
}

type MiniDumpWriteDumpFn = unsafe extern "system" fn(
    windows::Win32::Foundation::HANDLE,
    u32,
    windows::Win32::Foundation::HANDLE,
    MINIDUMP_TYPE,
    *const MINIDUMP_EXCEPTION_INFORMATION,
    *const core::ffi::c_void,
    *const core::ffi::c_void,
) -> windows::core::BOOL;

/// The calling thread's stack as "beckon.exe+0x1a2b3c" lines, innermost
/// first, skipping `skip` frames (the crash handler's own).
fn stack(skip: u32) -> Vec<String> {
    let mut frames = [std::ptr::null_mut(); PANIC_FRAMES];
    let n = unsafe { RtlCaptureStackBackTrace(skip, &mut frames, None) } as usize;
    frames[..n.min(PANIC_FRAMES)]
        .iter()
        .map(|&f| locate(f as usize))
        .collect()
}

/// Writes a minidump of this process, for the exception in `info` or, when it
/// is null (a panic), for the calling thread as it is. dbghelp is loaded from
/// System32 only, never from Beckon's own folder.
fn write_dump(info: *const EXCEPTION_POINTERS) -> Option<std::path::PathBuf> {
    if DUMPING.swap(true, Ordering::SeqCst) {
        return None;
    }
    let dir = dump_dir();
    std::fs::create_dir_all(&dir).ok()?;
    prune_dumps(&dir, KEEP_DUMPS.saturating_sub(1));
    let path = dir.join(format!("beckon-{}.dmp", crate::util::now_secs()));
    unsafe {
        let lib = LoadLibraryExW(w!("dbghelp.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let f = GetProcAddress(lib, s!("MiniDumpWriteDump"))?;
        let write: MiniDumpWriteDumpFn = std::mem::transmute(f);
        let wide = crate::util::wide(&path.to_string_lossy());
        let file = CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?;
        let ex = MINIDUMP_EXCEPTION_INFORMATION {
            ThreadId: GetCurrentThreadId(),
            ExceptionPointers: info as *mut _,
            ClientPointers: false.into(),
        };
        // Normal + thread info + memory the stacks point at: a few MB.
        let kind = MINIDUMP_TYPE(0x0000_1000 | 0x0000_0040);
        let ok = write(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            file,
            kind,
            if info.is_null() {
                std::ptr::null()
            } else {
                &ex
            },
            std::ptr::null(),
            std::ptr::null(),
        )
        .as_bool();
        let _ = CloseHandle(file);
        if ok {
            Some(path)
        } else {
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// Deletes the oldest dumps so at most `keep` remain.
fn prune_dumps(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dumps: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".dmp"))
        .map(|e| e.path())
        .collect();
    // Names carry the time in seconds, so name order is age order.
    dumps.sort();
    let extra = dumps.len().saturating_sub(keep);
    for p in dumps.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
}

unsafe extern "system" fn on_unhandled(info: *const EXCEPTION_POINTERS) -> i32 {
    let (code, addr) = unsafe {
        info.as_ref()
            .and_then(|p| p.ExceptionRecord.as_ref())
            .map(|r| (r.ExceptionCode.0, r.ExceptionAddress as usize))
            .unwrap_or((0, 0))
    };
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("unnamed").to_string();
    // A stack overflow leaves too little stack to write a dump safely.
    let dump = if code == STACK_OVERFLOW {
        None
    } else {
        write_dump(info)
    };
    record(&format!(
        "native crash code={:#010x} at={} thread={name} dump={}",
        code as u32,
        locate(addr),
        dump.as_ref()
            .map_or("none".into(), |p| p.display().to_string()),
    ));
    restore_once();
    EXCEPTION_CONTINUE_SEARCH
}

pub fn install() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        tracing::error!(thread = name, "panic: {info}");
        let frames = stack(1);
        let dump = write_dump(std::ptr::null());
        record(&format!(
            "panic thread={name}: {info}\n  dump={}\n  stack:\n    {}",
            dump.as_ref()
                .map_or("none".into(), |p| p.display().to_string()),
            frames.join("\n    "),
        ));
        restore_once();
        previous(info);
        // End the whole process, whichever thread panicked: the guard then
        // restarts Beckon cleanly (or hands the shell back after repeats).
        // TerminateProcess, not abort: see the module notes.
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), PANIC_EXIT);
        }
        std::process::abort();
    }));
    unsafe {
        SetUnhandledExceptionFilter(Some(on_unhandled));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn prune_keeps_newest() {
        let dir = std::env::temp_dir().join(format!("beckon-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for t in [100, 300, 200, 400] {
            std::fs::write(dir.join(format!("beckon-{t}.dmp")), b"x").unwrap();
        }
        std::fs::write(dir.join("keep.txt"), b"x").unwrap();
        super::prune_dumps(&dir, 2);
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, ["beckon-300.dmp", "beckon-400.dmp", "keep.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
