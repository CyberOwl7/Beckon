//! What belongs on the desktop. Explorer hides most of what Windows lists in
//! its desktop folder (This PC, Libraries, drives...) and tells its icon view
//! about new files. Without Explorer both are done here.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Profile, FOLDERID_PublicDesktop, SHGetDesktopFolder,
    SHGetNameFromIDList, SHCONTF_FOLDERS, SHCONTF_INCLUDEHIDDEN, SHCONTF_INCLUDESUPERHIDDEN,
    SHCONTF_NONFOLDERS, SIGDN_DESKTOPABSOLUTEPARSING,
};

use crate::util;

/// Windows' "Desktop icon settings": which system icons are hidden.
pub const HIDDEN_KEY: PCWSTR = windows::core::w!(
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel"
);
const RECYCLE_BIN: &str = "{645FF040-5081-101B-9F08-00AA002F954E}";
const USERS_FILES: &str = "{59031A47-3F72-44A7-89C5-5595FE6B30EE}";
/// The Control Panel as those settings call it, and as folders list it.
const CONTROL_PANEL: &str = "{5399E694-6CE5-4D6C-8FCE-1D8870FDCBA0}";
const CONTROL_PANEL_LISTED: [&str; 2] = [
    "{26EE0668-A00A-44D7-9371-BEB064C98683}",
    "{21EC2020-3AEA-1069-A2DD-08002B30309D}",
];

/// An item's id, freed when dropped.
pub struct Id(*mut ITEMIDLIST);

impl Id {
    /// Takes over an id that Windows handed out.
    pub fn new(id: *mut ITEMIDLIST) -> Id {
        Id(id)
    }

    pub fn get(&self) -> *const ITEMIDLIST {
        self.0
    }
}

impl Drop for Id {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const _)) }
    }
}

/// The full name of an item of the desktop folder: a path, or "::{...}".
pub fn name_of(id: *const ITEMIDLIST) -> Option<String> {
    unsafe {
        let name = SHGetNameFromIDList(id, SIGDN_DESKTOPABSOLUTEPARSING).ok()?;
        let text = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        text
    }
}

struct Places {
    /// The user's desktop folder and the one all users share.
    desktops: Vec<PathBuf>,
    profile: Option<PathBuf>,
}

fn known() -> &'static Places {
    static PLACES: OnceLock<Places> = OnceLock::new();
    PLACES.get_or_init(|| Places {
        desktops: [&FOLDERID_Desktop, &FOLDERID_PublicDesktop]
            .into_iter()
            .filter_map(crate::startmenu::folder)
            .collect(),
        profile: crate::startmenu::folder(&FOLDERID_Profile),
    })
}

fn same(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
}

/// Whether Explorer would show the item with this full name on the desktop.
pub fn shown(name: &str) -> bool {
    shown_with(name, known(), |id| {
        let id = HSTRING::from(id);
        [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .find_map(|root| util::reg_dword(root, HIDDEN_KEY, &id))
            .map(|v| v != 0)
    })
}

/// `hidden` looks a system icon up in Windows' desktop icon settings.
fn shown_with(name: &str, known: &Places, hidden: impl Fn(&str) -> Option<bool>) -> bool {
    let id = if let Some(id) = name.strip_prefix("::") {
        id.to_uppercase()
    } else {
        let path = Path::new(name);
        if path
            .parent()
            .is_some_and(|p| known.desktops.iter().any(|d| same(d, p)))
        {
            return true;
        }
        if !known.profile.as_ref().is_some_and(|p| same(p, path)) {
            return false; // a drive, or a folder like Documents
        }
        USERS_FILES.to_string()
    };
    let id = if CONTROL_PANEL_LISTED.contains(&id.as_str()) {
        CONTROL_PANEL
    } else {
        &id
    };
    // Without a setting only the Recycle Bin is there, as on a new PC. (Inside
    // another system folder: "{...}\::{...}", which has no setting.)
    !hidden(id).unwrap_or(id != RECYCLE_BIN)
}

/// Everything that should be on the desktop now, by full name. None when
/// Windows didn't list it.
pub fn list() -> Option<Vec<(String, Id)>> {
    let explorer = |name| {
        util::reg_dword(
            HKEY_CURRENT_USER,
            windows::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"),
            name,
        )
        .unwrap_or(0)
    };
    let mut what = SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0;
    if explorer(windows::core::w!("Hidden")) == 1 {
        what |= SHCONTF_INCLUDEHIDDEN.0;
        if explorer(windows::core::w!("ShowSuperHidden")) == 1 {
            what |= SHCONTF_INCLUDESUPERHIDDEN.0;
        }
    }
    let mut out = Vec::new();
    unsafe {
        let mut items = None;
        SHGetDesktopFolder()
            .ok()?
            .EnumObjects(HWND::default(), what as u32, &mut items)
            .ok()
            .ok()?;
        let items = items?;
        loop {
            let mut next = [std::ptr::null_mut()];
            let r = items.Next(&mut next, None);
            if r.is_err() {
                return None; // half a list would remove icons
            }
            if r != windows::Win32::Foundation::S_OK || next[0].is_null() {
                break;
            }
            let id = Id::new(next[0]);
            if let Some(name) = name_of(id.get()).filter(|n| shown(n)) {
                out.push((name, id));
            }
        }
    }
    Some(out)
}

/// Tells when files come to or go from the desktop's folders.
pub struct FolderWatch(Vec<HANDLE>);

impl FolderWatch {
    pub fn new() -> FolderWatch {
        let what = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            // Hidden or no longer hidden.
            | FILE_NOTIFY_CHANGE_ATTRIBUTES;
        let watch = |dir: &PathBuf| unsafe {
            FindFirstChangeNotificationW(&HSTRING::from(dir.as_os_str()), false, what)
                .map_err(|e| tracing::warn!("cannot watch a desktop folder: {e}"))
                .ok()
        };
        FolderWatch(known().desktops.iter().filter_map(watch).collect())
    }

    /// Signalled on a change; then call `again`.
    pub fn handles(&self) -> &[HANDLE] {
        &self.0
    }

    /// Goes on watching after a change. A folder that can't be watched any
    /// more is let go: its handle would stay signalled.
    pub fn again(&mut self, handle: HANDLE) {
        if let Err(e) = unsafe { FindNextChangeNotification(handle) } {
            tracing::warn!("a desktop folder is no longer watched: {e}");
            self.0.retain(|h| *h != handle);
            unsafe {
                let _ = FindCloseChangeNotification(handle);
            }
        }
    }
}

impl Drop for FolderWatch {
    fn drop(&mut self) {
        for h in &self.0 {
            unsafe {
                let _ = FindCloseChangeNotification(*h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places() -> Places {
        Places {
            desktops: vec![
                r"C:\Users\a\Desktop".into(),
                r"C:\Users\Public\Desktop".into(),
            ],
            profile: Some(r"C:\Users\a".into()),
        }
    }

    #[test]
    fn files_of_both_desktops_are_shown_and_nothing_else_on_disk() {
        let show = |n: &str| shown_with(n, &places(), |_| None);
        assert!(show(r"C:\Users\a\Desktop\x.txt"));
        assert!(show(r"c:\users\public\desktop\App.lnk"));
        assert!(!show(r"C:\Users\a\Documents"));
        assert!(!show(r"C:\Users\a\Desktop"));
        assert!(!show(r"C:\Users\a\Desktop\sub\x.txt"));
        assert!(!show(r"E:\"));
        assert!(!show(r"\\wsl.localhost"));
    }

    #[test]
    fn system_icons_follow_windows_settings() {
        const THIS_PC: &str = "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}";
        let bin = "::{645ff040-5081-101b-9f08-00aa002f954e}";
        let default = |n: &str| shown_with(n, &places(), |_| None);
        assert!(default(bin));
        assert!(!default(THIS_PC));
        assert!(!default("::{F874310E-B6B7-47DC-BC84-B9E6B38F5903}")); // Home
        assert!(!default(r"C:\Users\a"));
        assert!(!default(
            "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\\::{645FF040-5081-101B-9F08-00AA002F954E}"
        ));

        let all_on = |n: &str| shown_with(n, &places(), |_| Some(false));
        assert!(all_on(THIS_PC) && all_on(r"C:\Users\a"));
        assert!(!all_on(r"E:\"));
        assert!(!shown_with(bin, &places(), |_| Some(true)));
        // The Control Panel goes by another name in the settings.
        assert!(shown_with(
            "::{26EE0668-A00A-44D7-9371-BEB064C98683}",
            &places(),
            |id| (id == CONTROL_PANEL).then_some(false)
        ));
    }
}
