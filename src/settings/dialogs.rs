//! File dialogs and lists to pick from.

use super::*;

/// Shows the options of a long choice. Returns the picked one's index.
pub(super) fn pick_option(options: &[(String, String)], cur: &str, theme: Theme) -> Option<i32> {
    let items = options
        .iter()
        .enumerate()
        .map(|(i, (v, l))| crate::popup::Item::new(i + 1, l).checked(v == cur))
        .collect();
    let i = crate::popup::show(items, theme)?.checked_sub(1)?;
    (i < options.len()).then_some(i as i32)
}

/// A menu of running apps (windows and tray icons) that aren't `listed` yet.
pub(super) fn pick_running_app(cfg: &Config, listed: &[String]) -> Option<String> {
    let listed: Vec<String> = listed.iter().map(|a| crate::quiet::key(a)).collect();
    let (shown, hidden) = crate::tray::icons();
    let mut names: Vec<String> = crate::winlist::windows()
        .into_iter()
        .map(|w| crate::quiet::key(&w.exe))
        .chain(
            shown
                .iter()
                .chain(hidden.iter())
                .map(|t| crate::quiet::key(&t.exe)),
        )
        .filter(|k| crate::quiet::allowed(k) && !listed.contains(k))
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        crate::install::show_message(
            "Every running app is already on the list. Use Browse… to add another program.",
        );
        return None;
    }
    let items = names
        .iter()
        .enumerate()
        .map(|(i, n)| crate::popup::Item::new(i + 1, n))
        .collect();
    let theme = Theme::current(cfg.bar.theme, false);
    let i = crate::popup::show(items, theme)?;
    names.get(i.checked_sub(1)?).cloned()
}

/// Shows a file or folder picker; returns the chosen path.
pub fn pick(owner: HWND, folder: bool) -> Option<String> {
    pick_with(owner, folder, &[])
}

pub(super) fn pick_picture(owner: HWND) -> Option<String> {
    const PICTURES: [(&str, &str); 2] = [
        (
            "Pictures",
            "*.jpg;*.jpeg;*.jfif;*.png;*.bmp;*.dib;*.gif;*.tif;*.tiff;*.webp;*.heic;*.avif;*.jxl",
        ),
        ("All files", "*.*"),
    ];
    pick_with(owner, false, &PICTURES)
}

/// `types`: the kinds of files to choose from, as (name, patterns).
pub(super) fn pick_with(owner: HWND, folder: bool, types: &[(&str, &str)]) -> Option<String> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_NODEREFERENCELINKS,
        FOS_PICKFOLDERS,
    };
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut o = dlg.GetOptions().ok()? | FOS_FORCEFILESYSTEM | FOS_NODEREFERENCELINKS;
        if folder {
            o |= FOS_PICKFOLDERS;
        }
        dlg.SetOptions(o).ok()?;
        let (_keep, specs) = file_types(types);
        if !specs.is_empty() {
            dlg.SetFileTypes(&specs).ok()?;
        }
        chosen(&dlg, owner)
    }
}

/// Shows a file dialog and gives the path that was picked in it.
pub(super) unsafe fn chosen(
    dlg: &windows::Win32::UI::Shell::IFileDialog,
    owner: HWND,
) -> Option<String> {
    dlg.Show(Some(owner)).ok()?;
    let item = dlg.GetResult().ok()?;
    let path = item.GetDisplayName(windows::Win32::UI::Shell::SIGDN_FILESYSPATH);
    crate::util::take_pwstr(path.ok()?)
}

pub(super) const ZIP_FILTER: [(&str, &str); 1] = [("Beckon settings", "*.zip")];

/// File types for a file dialog. The texts must outlive the specs.
pub(super) fn file_types(
    types: &[(&str, &str)],
) -> (
    Vec<windows::core::HSTRING>,
    Vec<windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC>,
) {
    let strings: Vec<windows::core::HSTRING> = types
        .iter()
        .flat_map(|(n, p)| [util::wide(n), util::wide(p)])
        .collect();
    let specs = strings
        .chunks(2)
        .map(|c| windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC {
            pszName: util::pcwstr(&c[0]),
            pszSpec: util::pcwstr(&c[1]),
        })
        .collect();
    (strings, specs)
}

/// Asks where to save beckon-settings.zip.
pub(super) fn save_zip(owner: HWND) -> Option<std::path::PathBuf> {
    save_as(owner, &ZIP_FILTER, "zip", "beckon-settings.zip")
}

/// Asks where to save a file: its types, their ending and the name offered.
pub fn save_as(
    owner: HWND,
    types: &[(&str, &str)],
    ending: &str,
    name: &str,
) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{FileSaveDialog, IFileSaveDialog, FOS_OVERWRITEPROMPT};
    unsafe {
        let dlg: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let (_keep, specs) = file_types(types);
        dlg.SetFileTypes(&specs).ok()?;
        dlg.SetDefaultExtension(&util::wide(ending)).ok()?;
        dlg.SetFileName(&util::wide(name)).ok()?;
        let o = dlg.GetOptions().ok()? | FOS_OVERWRITEPROMPT;
        dlg.SetOptions(o).ok()?;
        chosen(&dlg, owner).map(Into::into)
    }
}

/// Asks for a settings zip to import.
pub(super) fn open_zip(owner: HWND) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog};
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let (_keep, specs) = file_types(&ZIP_FILTER);
        dlg.SetFileTypes(&specs).ok()?;
        chosen(&dlg, owner).map(Into::into)
    }
}

/// A program picked from the running apps that aren't `listed`, or by browsing.
/// Says that it `cant` be if it is part of Windows or Beckon.
pub(super) fn pick_program(
    part: i32,
    cfg: &Config,
    hwnd: HWND,
    listed: impl FnOnce() -> Vec<String>,
    cant: &str,
) -> Option<String> {
    let picked = if part == 0 {
        pick_running_app(cfg, &listed())
    } else {
        pick(hwnd, false)
    };
    let k = crate::quiet::key(&picked?);
    if crate::quiet::allowed(&k) {
        return Some(k);
    }
    crate::install::show_message(&format!("{k} is part of Windows or Beckon, so {cant}."));
    None
}
