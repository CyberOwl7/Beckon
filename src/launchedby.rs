//! What started the programs that run now: another program, the Task Scheduler,
//! or Windows itself. For telling apart what Beckon started at sign-in and what
//! something else did.

use std::collections::HashMap;

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum By {
    Scheduler,
    /// Windows started it when something asked for the app, as it does for
    /// Store apps. It doesn't tell what asked.
    Windows,
    /// Its program file name.
    Program(String),
    /// What started it has ended.
    Gone,
}

impl By {
    pub fn name(&self) -> &str {
        match self {
            By::Scheduler => "Task Scheduler",
            By::Windows => "Windows",
            By::Program(exe) => exe,
            By::Gone => "a program that has ended",
        }
    }
}

pub struct Running {
    /// Program file name, lower case.
    pub exe: String,
    pub by: By,
}

struct Process {
    exe: String,
    parent: u32,
}

fn processes() -> HashMap<u32, Process> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            map.insert(
                e.th32ProcessID,
                Process {
                    exe: String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase(),
                    parent: e.th32ParentProcessID,
                },
            );
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// The process the Task Scheduler service runs in.
fn scheduler() -> Option<u32> {
    unsafe {
        let manager = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).ok()?;
        let service = OpenServiceW(manager, windows::core::w!("Schedule"), SERVICE_QUERY_STATUS);
        let pid = service.ok().and_then(|service| {
            let mut buf = [0u8; std::mem::size_of::<SERVICE_STATUS_PROCESS>()];
            let mut need = 0;
            let ok =
                QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(&mut buf), &mut need);
            let _ = CloseServiceHandle(service);
            ok.ok()?;
            let status: SERVICE_STATUS_PROCESS = std::ptr::read_unaligned(buf.as_ptr().cast());
            Some(status.dwProcessId)
        });
        let _ = CloseServiceHandle(manager);
        pid.filter(|p| *p != 0)
    }
}

fn session(pid: u32) -> Option<u32> {
    let mut s = 0;
    unsafe { ProcessIdToSessionId(pid, &mut s) }.ok()?;
    Some(s)
}

/// None when Windows doesn't let Beckon look (a system process).
fn started(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let t = crate::util::process_started(h);
        let _ = CloseHandle(h);
        t
    }
}

fn origin(pid: u32, all: &HashMap<u32, Process>, scheduler: Option<u32>) -> By {
    let Some(parent) = all.get(&pid).map(|p| p.parent) else {
        return By::Gone;
    };
    if parent != 0 && Some(parent) == scheduler {
        return By::Scheduler;
    }
    let Some(p) = all.get(&parent) else {
        return By::Gone;
    };
    // The id of a parent that ended can be another program's by now: the real
    // one started before its child.
    if let (Some(a), Some(b)) = (started(parent), started(pid)) {
        if a > b {
            return By::Gone;
        }
    }
    match p.exe.as_str() {
        "svchost.exe" | "sihost.exe" => By::Windows,
        exe => By::Program(exe.to_string()),
    }
}

/// The apps of this sign-in, one line per program: the process that wasn't
/// started by the same program. Windows' own programs are left out.
pub fn running() -> Vec<Running> {
    let all = processes();
    let scheduler = scheduler();
    let here = session(unsafe { GetCurrentProcessId() });
    let mut out: Vec<Running> = Vec::new();
    let mut pids: Vec<&u32> = all.keys().collect();
    pids.sort();
    for &pid in pids {
        let exe = &all[&pid].exe;
        if !crate::quiet::allowed(exe)
            || exe == "taskhostw.exe"
            || out.iter().any(|r| r.exe == *exe)
            || session(pid).is_none()
            || session(pid) != here
        {
            continue;
        }
        let by = origin(pid, &all, scheduler);
        if by == By::Program(exe.clone()) {
            continue; // a helper process of the app
        }
        out.push(Running {
            exe: exe.clone(),
            by,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_started_a_program() {
        let p = |exe: &str, parent| Process {
            exe: exe.into(),
            parent,
        };
        // Ids no real process has, so that no start time is found.
        let all = HashMap::from([
            (4_000_000_001, p("svchost.exe", 0)),
            (4_000_000_005, p("svchost.exe", 0)),
            (4_000_000_009, p("edge.exe", 1)),
            (4_000_000_013, p("a.exe", 4_000_000_001)),
            (4_000_000_017, p("b.exe", 4_000_000_005)),
            (4_000_000_021, p("c.exe", 4_000_000_009)),
        ]);
        let by = |pid| origin(pid, &all, Some(4_000_000_001));
        assert_eq!(by(4_000_000_013), By::Scheduler);
        assert_eq!(by(4_000_000_017), By::Windows);
        assert_eq!(by(4_000_000_021), By::Program("edge.exe".into()));
        assert_eq!(by(4_000_000_009), By::Gone);
    }
}
