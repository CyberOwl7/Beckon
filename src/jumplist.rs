//! Jump lists, read-only: an app's recent files and its tasks (the shortcuts
//! apps add to their taskbar right-click menu, like "New private window").
//!
//! Recent files come from Windows' documented `IApplicationDocumentLists`.
//! Tasks come from the app's `CustomDestinations\<hash>.customDestinations-ms`
//! file, whose name is a CRC-64 of the app's ID (undocumented, but stable
//! since Windows 7); Beckon reads the shell links stored in it. Anything that
//! can't be read is simply left out.

use windows::core::{Interface, HSTRING, PWSTR};
use windows::Win32::Storage::EnhancedStorage::PKEY_Title;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::Common::IObjectArray;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::*;

/// Most items of each kind.
const MAX: usize = 10;

#[derive(Debug, Clone)]
pub struct Entry {
    pub title: String,
    /// What to start: a file, folder or program.
    pub target: String,
    pub args: String,
}

impl Entry {
    pub fn open(&self) {
        crate::apps::run(&self.target, &self.args);
    }

    /// Opens a recent file in the app whose list it is (`exe`), as Windows'
    /// jump list does, instead of the file type's default app.
    pub fn open_with(&self, exe: &str) {
        let lower = exe.to_lowercase();
        let own_app = lower.ends_with(".exe")
            && !lower.ends_with("\\applicationframehost.exe")
            && !lower.ends_with("\\explorer.exe");
        if !own_app || !self.args.is_empty() {
            self.open();
            return;
        }
        crate::startwin::user_launched(exe, "");
        let (exe, target) = (exe.to_string(), self.target.clone());
        // Looking for the file can take seconds on an unplugged network
        // drive: on the launcher thread, like the launch itself.
        crate::apps::on_launcher(move || {
            if std::path::Path::new(&target).exists() {
                crate::apps::run_now(&exe, &format!("\"{target}\""));
            } else {
                crate::apps::run_now(&target, "");
            }
        });
    }
}

#[derive(Debug, Clone, Default)]
pub struct JumpList {
    pub tasks: Vec<Entry>,
    pub recent: Vec<Entry>,
}

impl JumpList {
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.recent.is_empty()
    }
}

/// The jump list of the app with explicit ID `aumid` (may be empty) and
/// program `exe` (full path).
pub fn for_app(aumid: &str, exe: &str) -> JumpList {
    let ids = app_ids(aumid, exe);
    let mut out = JumpList::default();
    for id in &ids {
        if out.tasks.is_empty() {
            out.tasks = tasks(id);
        }
        if out.recent.is_empty() {
            out.recent = recent(id);
        }
        if !out.tasks.is_empty() && !out.recent.is_empty() {
            break;
        }
    }
    out
}

/// The IDs Windows may file the app's lists under: its explicit ID, or its
/// path with system folders written as known-folder GUIDs.
fn app_ids(aumid: &str, exe: &str) -> Vec<String> {
    let mut ids = Vec::new();
    if !aumid.is_empty() {
        ids.push(aumid.to_string());
    }
    if exe.is_empty() {
        return ids;
    }
    let folders = [
        // ProgramFiles (x64), ProgramFilesX86, System, SystemX86, Windows.
        ("ProgramW6432", "{6D809377-6AF0-444B-8957-A3773F02200E}"),
        (
            "ProgramFiles(x86)",
            "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}",
        ),
    ];
    use crate::util::strip_prefix_ci;
    for (var, guid) in folders {
        if let Ok(dir) = std::env::var(var) {
            if let Some(rest) = strip_prefix_ci(exe, &dir).filter(|_| !dir.is_empty()) {
                ids.push(format!("{guid}{rest}"));
            }
        }
    }
    if let Ok(win) = std::env::var("SystemRoot") {
        let sys = format!("{win}\\system32");
        let wow = format!("{win}\\syswow64");
        if let Some(rest) = strip_prefix_ci(exe, &sys) {
            ids.push(format!("{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}{rest}"));
        } else if let Some(rest) = strip_prefix_ci(exe, &wow) {
            ids.push(format!("{{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}}{rest}"));
        } else if let Some(rest) = strip_prefix_ci(exe, &win) {
            ids.push(format!("{{F38BF404-1D43-42F2-9305-67DE0B28FC23}}{rest}"));
        }
    }
    ids.push(exe.to_string());
    ids
}

/// Windows' jump list file name for an app ID: reflected CRC-64 (polynomial
/// 0x92C64265D32139A4, start all ones) of the upper-cased UTF-16LE ID.
pub fn hash(app_id: &str) -> String {
    let mut c: u64 = !0;
    for unit in app_id.to_uppercase().encode_utf16() {
        for b in unit.to_le_bytes() {
            c ^= b as u64;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x92C6_4265_D321_39A4
                } else {
                    c >> 1
                };
            }
        }
    }
    // Windows writes the number without leading zeros.
    format!("{c:x}")
}

fn recent(app_id: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    unsafe {
        let Ok(lists) = CoCreateInstance::<_, IApplicationDocumentLists>(
            &ApplicationDocumentLists,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return out;
        };
        if lists.SetAppID(&HSTRING::from(app_id)).is_err() {
            return out;
        }
        let Ok(arr) = lists.GetList::<IObjectArray>(ADLT_RECENT, MAX as u32) else {
            return out;
        };
        let n = arr.GetCount().unwrap_or(0);
        for i in 0..n {
            if let Ok(item) = arr.GetAt::<IShellItem>(i) {
                let name = take(item.GetDisplayName(SIGDN_NORMALDISPLAY).ok());
                let path = take(item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING).ok());
                if !path.is_empty() {
                    out.push(Entry {
                        title: if name.is_empty() { path.clone() } else { name },
                        target: path,
                        args: String::new(),
                    });
                }
            } else if let Ok(link) = arr.GetAt::<IShellLinkW>(i) {
                if let Some(e) = link_entry(&link) {
                    out.push(e);
                }
            }
        }
    }
    out
}

fn take(p: Option<PWSTR>) -> String {
    match p {
        Some(p) if !p.is_null() => unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        },
        _ => String::new(),
    }
}

/// CLSID_ShellLink as it is stored: {00021401-0000-0000-C000-000000000046}.
const LINK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

fn tasks(app_id: &str) -> Vec<Entry> {
    let Ok(appdata) = std::env::var("APPDATA") else {
        return Vec::new();
    };
    let path = format!(
        "{appdata}\\Microsoft\\Windows\\Recent\\CustomDestinations\\{}.customDestinations-ms",
        hash(app_id)
    );
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i + 16 <= bytes.len() && out.len() < MAX {
        if bytes[i..i + 16] != LINK_CLSID {
            i += 1;
            continue;
        }
        let start = i + 16;
        let (entry, used) = load_link(&bytes[start..]);
        if let Some(e) = entry {
            out.push(e);
        }
        i = start + used.max(1);
    }
    out
}

/// Loads one serialized shell link; returns it (None for separators and
/// unreadable ones) and how many bytes it used.
fn load_link(data: &[u8]) -> (Option<Entry>, usize) {
    unsafe {
        let Some(stream) = SHCreateMemStream(Some(data)) else {
            return (None, 0);
        };
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return (None, 0);
        };
        let Ok(persist) = link.cast::<IPersistStream>() else {
            return (None, 0);
        };
        if persist.Load(&stream).is_err() {
            return (None, 0);
        }
        let mut pos = 0u64;
        let _ = stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos));
        (link_entry(&link), pos as usize)
    }
}

/// The program a .lnk file starts.
pub fn shortcut_target(lnk: &std::path::Path) -> Option<String> {
    load_link(&std::fs::read(lnk).ok()?).0.map(|e| e.target)
}

fn link_entry(link: &IShellLinkW) -> Option<Entry> {
    unsafe {
        // Separators have no target and are skipped below.
        let store = link.cast::<IPropertyStore>().ok();
        let mut buf = [0u16; 1024];
        let _ = link.GetPath(&mut buf, std::ptr::null_mut(), 0);
        let target = from_buf(&buf);
        if target.is_empty() {
            return None;
        }
        let mut abuf = [0u16; 2048];
        let _ = link.GetArguments(&mut abuf);
        let args = from_buf(&abuf);
        let mut title = store
            .as_ref()
            .and_then(|s| s.GetValue(&PKEY_Title).ok())
            .map(|v| take(PropVariantToStringAlloc(&v).ok()))
            .unwrap_or_default();
        if title.is_empty() {
            let mut d = [0u16; 512];
            let _ = link.GetDescription(&mut d);
            title = from_buf(&d);
        }
        if title.starts_with('@') {
            // An indirect string like "@{Package...}" or "@shell32.dll,-123".
            let mut out = [0u16; 512];
            let src = HSTRING::from(title.as_str());
            if SHLoadIndirectString(&src, &mut out, None).is_ok() {
                title = from_buf(&out);
            }
        }
        if title.is_empty() {
            title = std::path::Path::new(&target)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
        }
        Some(Entry {
            title,
            target,
            args,
        })
    }
}

fn from_buf(b: &[u16]) -> String {
    let n = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n]).trim().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn hashes() {
        assert_eq!(
            super::hash("Microsoft.Windows.StickyNotes"),
            "337ed59af273c758"
        );
        assert_eq!(
            super::hash("{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\notepad.exe"),
            "9b9cdc69c1c24e2b"
        );
    }
}
