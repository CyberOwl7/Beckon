//! Apps from the shortcuts in the Start Menu folders. Windows keeps its own
//! list of apps (shell:AppsFolder), but that one can go without a freshly
//! installed app until the next restart, while the installer's shortcut is
//! there at once.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::*;

use crate::apps::{take_pwstr, App};

/// What a shortcut starts, as far as it tells.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Link {
    /// The program's path; empty when the shortcut names none.
    pub target: String,
    pub args: String,
    /// The app ID the shortcut carries, if any.
    pub aumid: String,
}

/// What tells one app from another, all lowercase.
#[derive(Default)]
pub struct Known {
    names: HashSet<String>,
    ids: HashSet<String>,
    programs: HashSet<(String, String)>,
}

impl Known {
    pub fn add(&mut self, name: &str, link: &Link) {
        self.names.insert(name.to_lowercase());
        if !link.aumid.is_empty() {
            self.ids.insert(link.aumid.to_lowercase());
        }
        if !link.target.is_empty() {
            self.programs.insert(program(link));
        }
    }

    fn has_name(&self, name: &str) -> bool {
        self.names.contains(&name.to_lowercase())
    }

    fn has(&self, name: &str, link: &Link) -> bool {
        self.has_name(name)
            || !link.aumid.is_empty() && self.ids.contains(&link.aumid.to_lowercase())
            || !link.target.is_empty() && self.programs.contains(&program(link))
    }
}

fn program(link: &Link) -> (String, String) {
    (link.target.to_lowercase(), link.args.trim().to_lowercase())
}

/// The Start Menu's shortcuts whose names `known` lacks. Needs no COM.
pub fn unlisted(known: &Known) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = [&FOLDERID_StartMenu, &FOLDERID_CommonStartMenu]
        .into_iter()
        .filter_map(folder)
        .collect();
    // What starts at sign-in, and the system tools search has as settings.
    let skip: Vec<PathBuf> = [
        &FOLDERID_Startup,
        &FOLDERID_CommonStartup,
        &FOLDERID_AdminTools,
        &FOLDERID_CommonAdminTools,
    ]
    .into_iter()
    .filter_map(folder)
    .collect();
    let mut found = shortcuts(roots, &skip);
    found.retain(|p| !known.has_name(&stem(p)));
    found
}

/// Reads `found` and gives the apps among them that `known` lacks. Call with
/// COM initialized.
pub fn apps(found: Vec<PathBuf>, known: &mut Known) -> Vec<App> {
    let mut out = Vec::new();
    for path in found {
        let Some(link) = read(&path) else { continue };
        let name = display_name(&path);
        if !is_app(&name, &link) || is_gone(&link.target) || known.has(&name, &link) {
            continue;
        }
        known.add(&name, &link);
        let target = path.to_string_lossy().into_owned();
        out.push(App {
            id: crate::appgroup::of_link(&target, &link),
            name,
            target,
        });
    }
    out
}

/// Where one of Windows' known folders is on this PC.
pub fn folder(id: &GUID) -> Option<PathBuf> {
    let p = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()? };
    let s = unsafe { take_pwstr(p) };
    (!s.is_empty()).then(|| s.into())
}

/// Every shortcut below `roots`, in a steady order.
fn shortcuts(roots: Vec<PathBuf>, skip: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = roots.into_iter().map(|p| (p, 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                if depth < 6 && !skip.iter().any(|s| same_path(s, &path)) {
                    stack.push((path, depth + 1));
                }
            } else if matches!(ext(&path).as_str(), "lnk" | "url" | "appref-ms") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

fn ext(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn stem(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The name Windows shows for a shortcut (some are translated), else its file name.
fn display_name(path: &Path) -> String {
    let shown = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(path.as_os_str()), None)
            .and_then(|i| i.GetDisplayName(SIGDN_NORMALDISPLAY))
            .map(|p| take_pwstr(p))
            .unwrap_or_default()
    };
    // With file extensions on show, some kinds come with theirs.
    let e = ext(path);
    let cut = shown.len().saturating_sub(e.len() + 1);
    let shown = match shown.get(cut..) {
        Some(end) if end.eq_ignore_ascii_case(&format!(".{e}")) => shown[..cut].to_string(),
        _ => shown,
    };
    if shown.is_empty() {
        stem(path)
    } else {
        shown
    }
}

/// What a shortcut starts; None for a link to a web page or an unreadable file.
fn read(path: &Path) -> Option<Link> {
    match ext(path).as_str() {
        "lnk" => unsafe { read_lnk(path) }
            .inspect_err(|e| tracing::debug!(path = %path.display(), "unreadable shortcut: {e}"))
            .ok(),
        "url" => {
            let text = std::fs::read(path).ok()?;
            let url = app_url(&String::from_utf8_lossy(&text))?;
            Some(Link {
                target: url,
                ..Default::default()
            })
        }
        _ => Some(Link::default()),
    }
}

unsafe fn read_lnk(path: &Path) -> windows::core::Result<Link> {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
    link.cast::<IPersistFile>()?
        .Load(&HSTRING::from(path.as_os_str()), STGM_READ)?;
    // Both can be missing (a link to a shell folder, an installer's own kind).
    let mut target = [0u16; 1024];
    let _ = link.GetPath(&mut target, std::ptr::null_mut(), 0);
    let mut args = [0u16; 2048];
    let _ = link.GetArguments(&mut args);
    let aumid = link
        .cast::<IPropertyStore>()
        .and_then(|s| s.GetValue(&PKEY_AppUserModel_ID))
        .and_then(|v| PropVariantToStringAlloc(&v))
        .map(|p| take_pwstr(p))
        .unwrap_or_default();
    Ok(Link {
        target: from_buf(&target),
        args: from_buf(&args),
        aumid,
    })
}

fn from_buf(b: &[u16]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..end])
}

/// The address in a .url file, unless it's a web page or a file (games use
/// these files with addresses like steam://rungameid/440).
fn app_url(text: &str) -> Option<String> {
    let url = text
        .lines()
        .find_map(|l| crate::util::strip_prefix_ci(l.trim(), "URL="))?
        .trim();
    let (scheme, _) = url.split_once(':')?;
    let scheme = scheme.to_lowercase();
    // One letter is a drive.
    (scheme.len() > 1 && !matches!(scheme.as_str(), "http" | "https" | "file" | "mailto"))
        .then(|| url.to_string())
}

/// Whether a shortcut is for an app, rather than its uninstaller, manual or folder.
fn is_app(name: &str, link: &Link) -> bool {
    const NOT_APPS: [&str; 12] = [
        "uninstall",
        "readme",
        "read me",
        "website",
        "web site",
        "homepage",
        "home page",
        "documentation",
        "user manual",
        "user guide",
        "release notes",
        "license agreement",
    ];
    let name = name.to_lowercase();
    if name.is_empty() || name.ends_with(" help") || NOT_APPS.iter().any(|w| name.contains(w)) {
        return false;
    }
    if link.target.is_empty() || !has_drive(&link.target) && !link.target.starts_with("\\\\") {
        return true; // it doesn't say, or an address
    }
    let lower = link.target.to_lowercase();
    let file = lower.rsplit('\\').next().unwrap_or_default();
    let Some((base, ext)) = file.rsplit_once('.') else {
        return false; // a folder
    };
    matches!(
        ext,
        "exe" | "com" | "bat" | "cmd" | "msc" | "cpl" | "jar" | "vbs" | "ps1" | "pyw"
    ) && !base.starts_with("unins")
        && base != "msiexec"
}

fn has_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// Whether the program is gone (a shortcut its uninstaller left behind). Only
/// asked of built-in drives: others may be unplugged, or slow to answer.
pub fn is_gone(target: &str) -> bool {
    const DRIVE_FIXED: u32 = 3;
    has_drive(target)
        && unsafe { GetDriveTypeW(&HSTRING::from(&target[..3])) } == DRIVE_FIXED
        && matches!(Path::new(target).try_exists(), Ok(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(target: &str, args: &str) -> Link {
        Link {
            target: target.into(),
            args: args.into(),
            ..Default::default()
        }
    }

    #[test]
    fn leaves_out_what_is_not_an_app() {
        let exe = link(r"C:\Program Files\Live2D Cubism 5.3\CubismEditor5.exe", "");
        assert!(is_app("Live2D Cubism Editor 5.3", &exe));
        assert!(!is_app("Uninstall", &exe));
        assert!(!is_app("ReadMe", &exe));
        assert!(!is_app("Live2D Website", &exe));
        assert!(!is_app("Remove Foo", &link(r"C:\Foo\unins000.exe", "")));
        assert!(!is_app(
            "Foo",
            &link(r"C:\Windows\System32\msiexec.exe", "/x {1}")
        ));
        assert!(!is_app("Foo notes", &link(r"C:\Foo\notes.pdf", "")));
        assert!(!is_app("Foo files", &link(r"C:\Foo", "")));
        assert!(is_app("Foo", &link("", "")));
        assert!(is_app("A game", &link("steam://rungameid/440", "")));
    }

    #[test]
    fn web_links_are_not_apps() {
        assert_eq!(
            app_url("[InternetShortcut]\r\nURL=steam://rungameid/440\r\n").as_deref(),
            Some("steam://rungameid/440")
        );
        assert_eq!(
            app_url("[InternetShortcut]\r\nURL=https://a.example\r\n"),
            None
        );
        assert_eq!(app_url("URL=C:\\x.html"), None);
        assert_eq!(app_url("nothing"), None);
    }

    #[test]
    fn knows_an_app_by_name_id_or_program() {
        let mut k = Known::default();
        let mut listed = link(r"C:\Foo\Foo.exe", "--a");
        listed.aumid = "Foo.App".into();
        k.add("Foo", &listed);
        assert!(k.has("foo", &link(r"C:\Other.exe", "")));
        assert!(k.has("Bar", &link(r"c:\foo\foo.exe", " --a ")));
        // The same program with other arguments is another app (web apps).
        assert!(!k.has("Bar", &link(r"C:\Foo\Foo.exe", "--b")));
        let mut same_id = link(r"C:\Foo\Launcher.exe", "");
        same_id.aumid = "foo.app".into();
        assert!(k.has("Bar", &same_id));
        assert!(!k.has("Bar", &Link::default()));
    }

    #[test]
    fn finds_and_reads_shortcuts_on_disk() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let root = std::env::temp_dir().join(format!("beckon-startmenu-{}", std::process::id()));
        let (sub, startup) = (root.join("Live2D"), root.join("Startup"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&startup).unwrap();
        let exe = root.join("Editor5.exe");
        std::fs::write(&exe, "x").unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let save = |lnk: &Path, target: &Path| {
                let l: IShellLinkW =
                    CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                l.SetPath(&HSTRING::from(target.as_os_str())).unwrap();
                l.cast::<IPersistFile>()
                    .unwrap()
                    .Save(&HSTRING::from(lnk.as_os_str()), true)
                    .unwrap();
            };
            save(&sub.join("Editor 5.3.lnk"), &exe);
            save(&sub.join("Editor again.lnk"), &exe);
            save(&sub.join("Gone.lnk"), &root.join("gone.exe"));
            save(&startup.join("At sign-in.lnk"), &exe);
        }
        std::fs::write(
            sub.join("Site.url"),
            "[InternetShortcut]\nURL=https://a.b\n",
        )
        .unwrap();
        std::fs::write(
            sub.join("Game.url"),
            "[InternetShortcut]\nURL=steam://run/1\n",
        )
        .unwrap();
        std::fs::write(sub.join("notes.txt"), "x").unwrap();
        let found = shortcuts(vec![root.clone()], &[startup]);
        assert_eq!(found.len(), 5);
        let got = apps(found, &mut Known::default());
        std::fs::remove_dir_all(&root).unwrap();
        let names: Vec<&str> = got.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Editor 5.3", "Game"]);
        assert!(got[0].target.ends_with("Editor 5.3.lnk"));
    }
}
