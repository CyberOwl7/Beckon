//! Windows' own list of Control Panel tasks ("Uninstall a program", "Change
//! screen saver" and so on), the folder known as "God Mode", for search.
//!
//! Windows lists the tasks but can't find one again by its name:
//! SHParseDisplayName turns every one of them down. So each is kept with what
//! it runs, from the task definitions in shell32.dll. That also tells which
//! ones lead nowhere on this PC: Windows still lists tasks for programs it no
//! longer comes with.

use std::collections::HashMap;
use std::path::Path;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::FreeLibrary;
use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::UI::Shell::*;

/// The task definitions in shell32.dll: an "XML" resource with this number.
const DEFINITIONS: usize = 21;

/// The tasks that lead somewhere on this PC: (name, command line). Slow: call
/// it off the UI thread, with COM initialized.
pub fn read() -> windows::core::Result<Vec<(String, String)>> {
    let commands = parse(&unsafe { definitions() }?);
    let (mut out, mut unknown, mut dead) = (Vec::new(), 0, 0);
    for (name, id) in unsafe { listed() }? {
        match commands.get(&id) {
            None => unknown += 1,
            Some(cmd) => {
                let cmd = moved(expand(cmd));
                if leads_nowhere(&cmd) {
                    dead += 1;
                } else {
                    out.push((name, cmd));
                }
            }
        }
    }
    tracing::info!(n = out.len(), dead, unknown, "control panel tasks read");
    Ok(out)
}

/// The tasks Windows lists: (name in the user's language, ID in upper case).
unsafe fn listed() -> windows::core::Result<Vec<(String, String)>> {
    let folder: IShellItem = SHCreateItemFromParsingName(
        &HSTRING::from("shell:::{ED7BA470-8E54-465E-825C-99712043E01C}"),
        None,
    )?;
    let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
    let mut out = Vec::new();
    loop {
        let mut got = [None];
        let mut n = 0u32;
        if items.Next(&mut got, Some(&mut n)).is_err() || n == 0 {
            break;
        }
        let Some(item) = got[0].take() else { break };
        let text = |kind| {
            item.GetDisplayName(kind)
                .map(|p| crate::apps::take_pwstr(p))
        };
        // The parsing name is "::{folder}\...\{task ID}".
        if let (Ok(name), Ok(path)) = (
            text(SIGDN_NORMALDISPLAY),
            text(SIGDN_DESKTOPABSOLUTEPARSING),
        ) {
            let id = path.rsplit('\\').next().unwrap_or_default();
            if !name.is_empty() && id.starts_with('{') {
                out.push((name, id.to_uppercase()));
            }
        }
    }
    Ok(out)
}

unsafe fn definitions() -> windows::core::Result<String> {
    let lib = LoadLibraryExW(
        w!("shell32.dll"),
        None,
        LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE | LOAD_LIBRARY_SEARCH_SYSTEM32,
    )?;
    let read = || {
        let found = FindResourceW(Some(lib), PCWSTR(DEFINITIONS as *const u16), w!("XML"));
        if found.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        let len = SizeofResource(Some(lib), found) as usize;
        let data = LockResource(LoadResource(Some(lib), found)?) as *const u8;
        if data.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        Ok(String::from_utf8_lossy(std::slice::from_raw_parts(data, len)).into_owned())
    };
    let text = read();
    let _ = FreeLibrary(lib);
    text
}

/// What each task runs, by its ID in upper case.
fn parse(xml: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for part in xml.split("<sh:task ").skip(1) {
        let Some((tag, rest)) = part.split_once('>') else {
            continue;
        };
        // One without a body only refers to a task defined elsewhere.
        let (Some(id), false) = (attribute(tag, "id"), tag.ends_with('/')) else {
            continue;
        };
        let body = rest.split("</sh:task>").next().unwrap_or_default();
        let command = between(body, "<sh:command>", "</sh:command>").map(plain);
        let page = || {
            let tag = between(body, "<sh2:controlpanel ", ">")?;
            let name = attribute(tag, "name")?;
            Some(match attribute(tag, "page") {
                Some(page) => format!("control.exe /name {name} /page {page}"),
                None => format!("control.exe /name {name}"),
            })
        };
        if let Some(cmd) = command.or_else(page) {
            out.insert(id.to_uppercase(), cmd);
        }
    }
    out
}

fn between<'a>(text: &'a str, from: &str, to: &str) -> Option<&'a str> {
    text.split_once(from)?.1.split_once(to).map(|(t, _)| t)
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = format!("{name}=\"");
    // At the start, or after a space: "id" is not the end of "idref" or "guid".
    let at = tag
        .match_indices(&start)
        .find(|(i, _)| *i == 0 || tag[..*i].ends_with(char::is_whitespace))?
        .0;
    tag[at + start.len()..]
        .split_once('"')
        .map(|(v, _)| plain(v))
}

/// XML text as plain text.
fn plain(text: &str) -> String {
    text.trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Fills in %windir% and the like.
fn expand(cmd: &str) -> String {
    let from = HSTRING::from(cmd);
    let mut buf = vec![0u16; 1024];
    let n = unsafe { ExpandEnvironmentStringsW(&from, Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return cmd.to_string();
    }
    String::from_utf16_lossy(&buf[..n - 1])
}

/// Where a task's page is now, if Windows still names a place it left.
fn moved(cmd: String) -> String {
    // "Turn High Contrast on or off": opens Personalization's first page.
    if cmd.ends_with("desk.cpl,,2") {
        return "ms-settings:easeofaccess-highcontrast".into();
    }
    cmd
}

/// What to open for `cmd` while Explorer isn't running. Explorer's own pages
/// silently don't open then. None if nothing else does the same.
pub fn without_explorer(cmd: &str) -> Option<&str> {
    let (program, args) = split(cmd);
    match args.to_ascii_lowercase().as_str() {
        // Folder Options, and its tasks for hidden files and file extensions.
        "folders" | "shell32.dll,options_rundll 7" => Some("ms-settings:developers"),
        "/name microsoft.taskbar" => Some("ms-settings:taskbar"),
        // Folder Options for single or double clicks, for search and for the
        // navigation pane.
        "/name microsoft.folderoptions"
        | "shell32.dll,options_rundll 2"
        | "shell32.dll,options_rundll 8" => None,
        "" if program == "ms-availablenetworks:" => Some("ms-settings:network-wifi"),
        _ => Some(cmd),
    }
}

/// A command line's program and its arguments. The program's path may have
/// spaces without being quoted.
pub fn split(cmd: &str) -> (&str, &str) {
    if let Some((program, args)) = cmd.strip_prefix('"').and_then(|c| c.split_once('"')) {
        return (program, args.trim_start());
    }
    let lower = cmd.to_ascii_lowercase();
    let end = match lower.find(".exe ") {
        Some(i) => i + 4,
        None if lower.ends_with(".exe") => cmd.len(),
        None => cmd.find(' ').unwrap_or(cmd.len()),
    };
    (&cmd[..end], cmd[end..].trim_start())
}

/// Whether nothing would open: `cmd` needs a program or library this Windows
/// doesn't have, or its old help pages.
pub fn leads_nowhere(cmd: &str) -> bool {
    if cmd.starts_with("mshelp:") {
        return true;
    }
    let (program, args) = split(cmd);
    std::iter::once(program)
        .chain(args.split([' ', ',']))
        .filter(|f| {
            let ext = f.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
            matches!(ext.as_deref(), Some("exe" | "dll" | "cpl" | "msc"))
        })
        .any(|f| !exists(f))
}

/// Looks for a file where the shell would find it: by its path, else in
/// Windows' own folders.
fn exists(file: &str) -> bool {
    let path = Path::new(file);
    if path.is_absolute() {
        return path.exists();
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let root = Path::new(&root);
    root.join("System32").join(path).exists() || root.join(path).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_each_task_runs() {
        let xml = concat!(
            r#"<applications><application id="{D555645E-D4F8-4C29-A827-D93C859C4F2A}">"#,
            r#"<sh:task id="{040873cb-404A-49FE-A254-A9BB9CEFAEA5}"><sh:name>@shell32.dll,-24722</sh:name> "#,
            r#"<sh2:controlpanel name="Microsoft.ProgramsAndFeatures"/></sh:task> "#,
            r#"<sh:task id="{C3915CF9-A3D9-4EFD-B209-62C05793EE0F}"><sh:name>@shell32.dll,-24068</sh:name> "#,
            r#"<sh2:controlpanel name="Microsoft.EaseOfAccessCenter" page="pageEasierToSee" /></sh:task> "#,
            r#"<sh:task id="{37092408-D49C-451D-B56D-78B243DC475C}" needsElevation="true"><sh:name>x</sh:name> "#,
            r#"<sh:command>%windir%\system32\a.exe -x &amp; y</sh:command> </sh:task> "#,
            r#"<category id="2"><sh:task idref="{08D48377-1C06-416D-B382-61E8D5F6CD18}"/></category>"#,
            r#"<sh:task id="{11111111-1C06-416D-B382-61E8D5F6CD18}"><sh:name>nothing</sh:name></sh:task>"#,
            r#"</application></applications>"#
        );
        let tasks = parse(xml);
        let of = |id: &str| tasks.get(id).map(String::as_str);
        assert_eq!(tasks.len(), 3);
        assert_eq!(
            of("{040873CB-404A-49FE-A254-A9BB9CEFAEA5}"),
            Some("control.exe /name Microsoft.ProgramsAndFeatures")
        );
        assert_eq!(
            of("{C3915CF9-A3D9-4EFD-B209-62C05793EE0F}"),
            Some("control.exe /name Microsoft.EaseOfAccessCenter /page pageEasierToSee")
        );
        assert_eq!(
            of("{37092408-D49C-451D-B56D-78B243DC475C}"),
            Some(r"%windir%\system32\a.exe -x & y")
        );
    }

    #[test]
    fn splits_program_from_arguments() {
        for (cmd, program, args) in [
            ("control.exe main.cpl,@1", "control.exe", "main.cpl,@1"),
            ("control.exe", "control.exe", ""),
            ("devmgmt.msc", "devmgmt.msc", ""),
            ("ms-settings:display", "ms-settings:display", ""),
            (
                r"C:\Program Files\Windows Photo Viewer\ImagingDevices.exe",
                r"C:\Program Files\Windows Photo Viewer\ImagingDevices.exe",
                "",
            ),
            (r"C:\My Tools\A.EXE /x y", r"C:\My Tools\A.EXE", "/x y"),
            (r#""C:\My Tools\a.exe" /x"#, r"C:\My Tools\a.exe", "/x"),
        ] {
            assert_eq!(split(cmd), (program, args), "{cmd}");
        }
    }

    #[test]
    fn finds_pages_that_moved_or_need_explorer() {
        let run = |args: &str| format!(r"C:\Windows\system32\rundll32.exe shell32.dll,{args}");
        assert_eq!(
            moved(run("Control_RunDLL desk.cpl,,2")),
            "ms-settings:easeofaccess-highcontrast"
        );
        for same in ["Control_RunDLL desk.cpl,,0", "Control_RunDLL intl.cpl"] {
            assert_eq!(moved(run(same)), run(same));
            assert_eq!(without_explorer(&run(same)), Some(run(same).as_str()));
        }
        for (cmd, instead) in [
            ("control.exe folders", Some("ms-settings:developers")),
            (&run("Options_RunDLL 7"), Some("ms-settings:developers")),
            (&run("Options_RunDLL 2"), None),
            ("control.exe /name Microsoft.FolderOptions", None),
            (
                "control.exe /name Microsoft.Taskbar",
                Some("ms-settings:taskbar"),
            ),
            ("ms-availablenetworks:", Some("ms-settings:network-wifi")),
            ("ms-settings:display", Some("ms-settings:display")),
            ("control.exe", Some("control.exe")),
        ] {
            assert_eq!(without_explorer(cmd), instead, "{cmd}");
        }
    }

    #[test]
    fn knows_which_commands_lead_nowhere() {
        let root = std::env::var("SystemRoot").unwrap();
        assert!(leads_nowhere("mshelp://windows/?id=1"));
        assert!(leads_nowhere("control.exe no-such.cpl"));
        assert!(leads_nowhere("no-such.msc"));
        assert!(leads_nowhere(&format!(
            r"{root}\system32\rundll32.exe no-such.dll,Entry 5"
        )));
        assert!(!leads_nowhere("control.exe /name Microsoft.Sound"));
        assert!(!leads_nowhere("ms-availablenetworks:"));
        assert!(!leads_nowhere("regedit.exe"));
        assert!(!leads_nowhere(&format!(
            r"{root}\system32\rundll32.exe shell32.dll,Control_RunDLL"
        )));
    }
}
