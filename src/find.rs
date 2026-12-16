//! Search beyond apps and windows: files, browser tabs and Settings pages.
//!
//! Both the start menu and the cursor menu use this. Settings pages are a
//! static list matched on the UI thread. Files and tabs are slow to look up,
//! so a worker thread does it: a menu calls `request` as the query changes,
//! the worker posts `WM_BECKON_FOUND` back to that menu's window when done,
//! and the menu picks the results up with `results`. Older queries are
//! dropped when a newer one arrives.
//!
//! Files come from the Windows Search index (through a shell search folder)
//! and from Beckon's own small index of the user folders, which also covers
//! the case where Windows Search is turned off. Tabs come from UI Automation
//! on Edge, Chrome, Brave, Vivaldi, Opera and Firefox windows.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::search::score;

/// Posted to the window that asked, with the request's generation in wParam.
pub const WM_BECKON_FOUND: u32 = WM_APP + 40;

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    File {
        path: String,
        name: String,
        folder: bool,
    },
    Tab {
        hwnd: isize,
        title: String,
        browser: String,
    },
    Setting {
        uri: &'static str,
        name: &'static str,
    },
}

impl Found {
    pub fn title(&self) -> &str {
        match self {
            Found::File { name, .. } => name,
            Found::Tab { title, .. } => title,
            Found::Setting { name, .. } => name,
        }
    }

    /// The short gray text beside the title.
    pub fn subtitle(&self) -> String {
        match self {
            Found::File { path, .. } => Path::new(path)
                .parent()
                .map(|p| shorten_home(&p.display().to_string()))
                .unwrap_or_default(),
            Found::Tab { browser, .. } => format!("{browser} tab"),
            Found::Setting { .. } => "Settings".into(),
        }
    }

    /// Segoe Fluent Icons glyph for results without a real icon.
    pub fn glyph(&self) -> char {
        match self {
            Found::File { folder: true, .. } => '\u{E8B7}',
            Found::File { .. } => '\u{E8A5}',
            Found::Tab { .. } => '\u{E774}',
            Found::Setting { .. } => '\u{E713}',
        }
    }

    /// Opens a file, switches to a tab or opens a Settings page. Call on the UI thread.
    pub fn open(&self) {
        match self {
            Found::File { path, .. } => crate::apps::open(path),
            Found::Setting { uri, .. } => crate::apps::open(uri),
            Found::Tab { hwnd, title, .. } => {
                crate::winlist::activate(crate::util::isize_to_hwnd(*hwnd));
                if let Some(tx) = worker() {
                    let _ = tx.send(Job::SelectTab(*hwnd, title.clone()));
                }
            }
        }
    }
}

fn shorten_home(p: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(home) if p.len() >= home.len() && p[..home.len()].eq_ignore_ascii_case(&home) => {
            format!("~{}", &p[home.len()..])
        }
        _ => p.to_string(),
    }
}

// ---------- Settings pages ----------

/// (name, extra search words, uri)
const SETTINGS: &[(&str, &str, &str)] = &[
    (
        "Display",
        "screen resolution scale monitor hdr",
        "ms-settings:display",
    ),
    ("Night light", "blue light warm", "ms-settings:nightlight"),
    (
        "Sound",
        "audio volume speakers microphone output input",
        "ms-settings:sound",
    ),
    ("Volume mixer", "app volume", "ms-settings:apps-volume"),
    (
        "Notifications",
        "do not disturb focus alerts",
        "ms-settings:notifications",
    ),
    ("Focus", "focus assist do not disturb", "ms-settings:focus"),
    (
        "Power & battery",
        "sleep energy saver battery power mode",
        "ms-settings:powersleep",
    ),
    (
        "Storage",
        "disk space cleanup storage sense",
        "ms-settings:storagesense",
    ),
    (
        "Multitasking",
        "snap windows alt tab desktops",
        "ms-settings:multitasking",
    ),
    (
        "Clipboard",
        "clipboard history paste",
        "ms-settings:clipboard",
    ),
    ("Remote Desktop", "rdp", "ms-settings:remotedesktop"),
    (
        "About this PC",
        "system info name specs rename pc",
        "ms-settings:about",
    ),
    (
        "Bluetooth & devices",
        "bluetooth pair devices",
        "ms-settings:bluetooth",
    ),
    (
        "Printers & scanners",
        "printer scanner",
        "ms-settings:printers",
    ),
    (
        "Mouse",
        "pointer speed scroll buttons",
        "ms-settings:mousetouchpad",
    ),
    (
        "Touchpad",
        "gestures trackpad",
        "ms-settings:devices-touchpad",
    ),
    ("Pen & Windows Ink", "pen stylus", "ms-settings:pen"),
    ("AutoPlay", "usb autoplay", "ms-settings:autoplay"),
    (
        "Network & internet",
        "network internet ethernet",
        "ms-settings:network-status",
    ),
    ("Wi-Fi", "wifi wireless wlan", "ms-settings:network-wifi"),
    ("VPN", "vpn", "ms-settings:network-vpn"),
    ("Proxy", "proxy", "ms-settings:network-proxy"),
    (
        "Mobile hotspot",
        "hotspot tethering",
        "ms-settings:network-mobilehotspot",
    ),
    (
        "Airplane mode",
        "flight",
        "ms-settings:network-airplanemode",
    ),
    (
        "Background",
        "wallpaper desktop picture",
        "ms-settings:personalization-background",
    ),
    (
        "Colors",
        "accent dark mode light mode theme transparency",
        "ms-settings:colors",
    ),
    ("Themes", "theme", "ms-settings:themes"),
    ("Lock screen", "lock screen", "ms-settings:lockscreen"),
    ("Fonts", "font", "ms-settings:fonts"),
    ("Start", "start menu", "ms-settings:personalization-start"),
    ("Taskbar", "taskbar", "ms-settings:taskbar"),
    (
        "Installed apps",
        "uninstall programs apps features",
        "ms-settings:appsfeatures",
    ),
    (
        "Default apps",
        "default browser file types",
        "ms-settings:defaultapps",
    ),
    (
        "Startup apps",
        "autostart startup",
        "ms-settings:startupapps",
    ),
    (
        "Optional features",
        "features",
        "ms-settings:optionalfeatures",
    ),
    ("Your info", "account picture", "ms-settings:yourinfo"),
    (
        "Sign-in options",
        "password pin windows hello fingerprint",
        "ms-settings:signinoptions",
    ),
    (
        "Email & accounts",
        "accounts mail",
        "ms-settings:emailandaccounts",
    ),
    (
        "Other users",
        "family users accounts",
        "ms-settings:otherusers",
    ),
    ("Date & time", "clock time zone", "ms-settings:dateandtime"),
    (
        "Language & region",
        "language region keyboard input",
        "ms-settings:regionlanguage",
    ),
    ("Typing", "keyboard autocorrect", "ms-settings:typing"),
    ("Speech", "voice microphone", "ms-settings:speech"),
    ("Game Mode", "gaming", "ms-settings:gaming-gamemode"),
    ("Game Bar", "xbox capture", "ms-settings:gaming-gamebar"),
    (
        "Text size",
        "font size accessibility",
        "ms-settings:easeofaccess-display",
    ),
    (
        "Mouse pointer and touch",
        "cursor size",
        "ms-settings:easeofaccess-mousepointer",
    ),
    (
        "Contrast themes",
        "high contrast",
        "ms-settings:easeofaccess-highcontrast",
    ),
    (
        "Narrator",
        "screen reader",
        "ms-settings:easeofaccess-narrator",
    ),
    ("Magnifier", "zoom", "ms-settings:easeofaccess-magnifier"),
    (
        "Privacy & security",
        "privacy permissions",
        "ms-settings:privacy",
    ),
    ("Location", "gps", "ms-settings:privacy-location"),
    ("Camera privacy", "webcam", "ms-settings:privacy-webcam"),
    (
        "Microphone privacy",
        "mic",
        "ms-settings:privacy-microphone",
    ),
    (
        "Windows Security",
        "defender antivirus virus firewall",
        "windowsdefender:",
    ),
    ("For developers", "developer mode", "ms-settings:developers"),
    (
        "Windows Update",
        "updates upgrade",
        "ms-settings:windowsupdate",
    ),
    ("Recovery", "reset restore", "ms-settings:recovery"),
    (
        "Activation",
        "license product key",
        "ms-settings:activation",
    ),
    ("Troubleshoot", "fix problems", "ms-settings:troubleshoot"),
    ("Graphics", "gpu", "ms-settings:display-advancedgraphics"),
];

/// Settings pages that match, best first, with their score.
pub fn settings(q: &str) -> Vec<(u32, Found)> {
    if q.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(u32, Found)> = SETTINGS
        .iter()
        .filter_map(|(name, words, uri)| {
            let by_name = score(q, name);
            // Keywords count less, and not for single letters.
            let by_word = (q.trim().len() > 1)
                .then(|| score(q, words).filter(|s| *s >= 600).map(|s| s - 200))
                .flatten();
            let s = by_name.max(by_word)?;
            Some((s, Found::Setting { uri, name }))
        })
        .collect();
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out.truncate(4);
    out
}

// ---------- Worker ----------

enum Job {
    Search(Request),
    SelectTab(isize, String),
}

struct Request {
    gen: u64,
    query: String,
    notify: isize,
    browsers: Vec<(isize, String)>,
    files: bool,
    tabs: bool,
}

static GEN: AtomicU64 = AtomicU64::new(0);
static RESULTS: Mutex<(u64, Vec<(u32, Found)>)> = Mutex::new((0, Vec::new()));
static WORKER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();

fn worker() -> Option<Sender<Job>> {
    let m = WORKER.get_or_init(|| {
        let (tx, rx) = channel();
        let _ = std::thread::Builder::new()
            .name("beckon-find".into())
            .spawn(move || run(rx));
        Mutex::new(tx)
    });
    m.lock().ok().map(|s| s.clone())
}

const BROWSERS: &[(&str, &str)] = &[
    ("msedge.exe", "Edge"),
    ("chrome.exe", "Chrome"),
    ("brave.exe", "Brave"),
    ("vivaldi.exe", "Vivaldi"),
    ("opera.exe", "Opera"),
    ("firefox.exe", "Firefox"),
    ("librewolf.exe", "LibreWolf"),
    ("floorp.exe", "Floorp"),
    ("zen.exe", "Zen"),
];

pub fn browser_name(exe: &str) -> Option<&'static str> {
    BROWSERS
        .iter()
        .find(|(e, _)| e.eq_ignore_ascii_case(exe))
        .map(|(_, n)| *n)
}

/// Starts a search for files and tabs; `notify` gets `WM_BECKON_FOUND` with
/// the returned generation when results are ready. Call on the UI thread.
pub fn request(query: &str, notify: HWND, files: bool, tabs: bool) -> u64 {
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let q = query.trim();
    if q.is_empty() || (!files && !tabs) {
        if let Ok(mut r) = RESULTS.lock() {
            *r = (gen, Vec::new());
        }
        return gen;
    }
    let browsers = if tabs {
        crate::winlist::windows_mru()
            .into_iter()
            .filter_map(|w| browser_name(&w.exe).map(|n| (w.hwnd.0 as isize, n.to_string())))
            .collect()
    } else {
        Vec::new()
    };
    if let Some(tx) = worker() {
        let _ = tx.send(Job::Search(Request {
            gen,
            query: q.to_string(),
            notify: notify.0 as isize,
            browsers,
            files,
            tabs,
        }));
    }
    gen
}

/// Results for generation `gen`, if they are in.
pub fn results(gen: u64) -> Option<Vec<(u32, Found)>> {
    let r = RESULTS.lock().ok()?;
    (r.0 == gen).then(|| r.1.clone())
}

/// Starts building Beckon's own file index in the background (once).
pub fn warm_up() {
    index::ensure();
}

fn run(rx: Receiver<Job>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut tabs = TabCache::default();
    while let Ok(mut job) = rx.recv() {
        // Only the newest search matters.
        while let Ok(next) = rx.try_recv() {
            match (&job, &next) {
                (Job::Search(_), Job::Search(_)) => job = next,
                _ => {
                    handle(job, &mut tabs);
                    job = next;
                }
            }
        }
        handle(job, &mut tabs);
    }
}

fn handle(job: Job, tabs: &mut TabCache) {
    match job {
        Job::SelectTab(hwnd, title) => {
            if let Err(e) = select_tab(hwnd, &title) {
                tracing::warn!("could not switch to the tab: {e}");
            }
        }
        Job::Search(req) => {
            let mut out: Vec<(u32, Found)> = Vec::new();
            if req.tabs {
                tabs.refresh(&req.browsers);
                for (hwnd, browser, titles) in &tabs.windows {
                    let mut seen: Vec<&String> = Vec::new();
                    for t in titles {
                        // The same tab can show up twice in the UI tree.
                        if seen.contains(&t) {
                            continue;
                        }
                        seen.push(t);
                        if let Some(s) = score(&req.query, t) {
                            out.push((
                                s,
                                Found::Tab {
                                    hwnd: *hwnd,
                                    title: t.clone(),
                                    browser: browser.clone(),
                                },
                            ));
                        }
                    }
                }
            }
            if stale(req.gen) {
                return;
            }
            if req.files {
                // Rebuild Beckon's own index first if it is over a minute old
                // (about a second), so files made since then are found.
                index::refresh_if_older(Duration::from_secs(60));
                if stale(req.gen) {
                    return;
                }
                let mut files = index::search(&req.query, 12);
                match windows_search(&req.query, req.gen, 12) {
                    Ok(more) => {
                        for f in more {
                            if !files.iter().any(|(_, x)| x == &f.1) {
                                files.push(f);
                            }
                        }
                    }
                    Err(e) => tracing::debug!("Windows Search query failed: {e}"),
                }
                out.extend(files);
            }
            if stale(req.gen) {
                return;
            }
            out.sort_by_key(|x| std::cmp::Reverse(x.0));
            if let Ok(mut r) = RESULTS.lock() {
                *r = (req.gen, out);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(crate::util::isize_to_hwnd(req.notify)),
                    WM_BECKON_FOUND,
                    WPARAM(req.gen as usize),
                    LPARAM(0),
                );
            }
        }
    }
}

fn stale(gen: u64) -> bool {
    GEN.load(Ordering::SeqCst) != gen
}

// ---------- Files: Windows Search ----------

fn file_found(path: &Path) -> Option<Found> {
    let name = path.file_name()?.to_string_lossy().to_string();
    Some(Found::File {
        path: path.display().to_string(),
        name,
        folder: path.is_dir(),
    })
}

/// Asks the Windows Search index, through a shell search folder scoped to the
/// user's profile. Gives up early when a newer query arrives.
fn windows_search(q: &str, gen: u64, limit: usize) -> windows::core::Result<Vec<(u32, Found)>> {
    use windows::Win32::Storage::EnhancedStorage::PKEY_ItemNameDisplay;
    use windows::Win32::System::Search::Common::COP_VALUE_CONTAINS;
    use windows::Win32::System::Search::{
        ConditionFactory, IConditionFactory2, CONDITION_CREATION_DEFAULT,
    };
    let Ok(home) = std::env::var("USERPROFILE") else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    unsafe {
        let factory: ISearchFolderItemFactory =
            CoCreateInstance(&SearchFolderItemFactory, None, CLSCTX_INPROC_SERVER)?;
        let conditions: IConditionFactory2 =
            CoCreateInstance(&ConditionFactory, None, CLSCTX_INPROC_SERVER)?;
        let cond: windows::Win32::System::Search::ICondition = conditions.CreateStringLeaf(
            &PKEY_ItemNameDisplay,
            COP_VALUE_CONTAINS,
            &HSTRING::from(q),
            PCWSTR::null(),
            CONDITION_CREATION_DEFAULT,
        )?;
        factory.SetCondition(&cond)?;
        let scope: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(home), None)?;
        let scopes: IShellItemArray = SHCreateShellItemArrayFromShellItem(&scope)?;
        factory.SetScope(&scopes)?;
        let folder: IShellItem = factory.GetShellItem()?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let started = Instant::now();
        loop {
            if stale(gen) || out.len() >= limit || started.elapsed() > Duration::from_secs(3) {
                break;
            }
            let mut buf = [None];
            let mut got = 0u32;
            if items.Next(&mut buf, Some(&mut got)).is_err() || got == 0 {
                break;
            }
            let Some(item) = buf[0].take() else { break };
            let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) else {
                continue;
            };
            let path = PathBuf::from(p.to_string().unwrap_or_default());
            CoTaskMemFree(Some(p.0 as *const _));
            let Some(f) = file_found(&path) else { continue };
            // The index matches anywhere in the name; rank like everything else.
            let s = score(q, f.title()).unwrap_or(300);
            out.push((s.saturating_sub(100), f));
        }
    }
    Ok(out)
}

// ---------- Files: Beckon's own index ----------

mod index {
    use super::*;

    struct Entry {
        lower: String,
        path: PathBuf,
    }

    static ENTRIES: RwLock<Vec<Entry>> = RwLock::new(Vec::new());
    static BUILT: Mutex<Option<Instant>> = Mutex::new(None);
    const MAX: usize = 150_000;
    const REFRESH: Duration = Duration::from_secs(15 * 60);

    /// Rebuilds the index on this thread when it is older than `age`.
    pub fn refresh_if_older(age: Duration) {
        let due = match BUILT.lock() {
            Ok(mut b) => {
                let due = !b.is_some_and(|t| t.elapsed() < age);
                if due {
                    *b = Some(Instant::now());
                }
                due
            }
            Err(_) => false,
        };
        if due {
            build();
        }
    }

    /// Builds or refreshes the index in the background when it is missing or old.
    pub fn ensure() {
        let mut b = match BUILT.lock() {
            Ok(b) => b,
            Err(_) => return,
        };
        if b.is_some_and(|t| t.elapsed() < REFRESH) {
            return;
        }
        *b = Some(Instant::now());
        let _ = std::thread::Builder::new()
            .name("beckon-index".into())
            .spawn(build);
    }

    fn roots() -> Vec<PathBuf> {
        let Ok(home) = std::env::var("USERPROFILE") else {
            return Vec::new();
        };
        let home = PathBuf::from(home);
        let mut out: Vec<PathBuf> = [
            "Desktop",
            "Documents",
            "Downloads",
            "Pictures",
            "Music",
            "Videos",
        ]
        .iter()
        .map(|d| home.join(d))
        .collect();
        // OneDrive folders ("OneDrive", "OneDrive - Company").
        if let Ok(rd) = std::fs::read_dir(&home) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("OneDrive") {
                    out.push(e.path());
                }
            }
        }
        out.retain(|p| p.is_dir());
        out
    }

    fn skip_dir(name: &str) -> bool {
        name.starts_with('.')
            || name.starts_with('$')
            || matches!(
                name.to_ascii_lowercase().as_str(),
                "node_modules" | "target" | "__pycache__" | "appdata" | "venv" | "obj" | "bin"
            )
    }

    fn build() {
        let started = Instant::now();
        let mut entries = Vec::new();
        let mut stack: Vec<(PathBuf, u32)> = roots().into_iter().map(|p| (p, 0)).collect();
        while let Some((dir, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                if entries.len() >= MAX {
                    break;
                }
                let name = e.file_name().to_string_lossy().to_string();
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if skip_dir(&name) {
                        continue;
                    }
                    if depth < 7 {
                        stack.push((e.path(), depth + 1));
                    }
                } else if name.eq_ignore_ascii_case("desktop.ini") {
                    continue;
                }
                entries.push(Entry {
                    lower: name.to_lowercase(),
                    path: e.path(),
                });
            }
        }
        tracing::info!(
            files = entries.len(),
            ms = started.elapsed().as_millis() as u64,
            "file index built"
        );
        if let Ok(mut w) = ENTRIES.write() {
            *w = entries;
        }
    }

    pub fn search(q: &str, limit: usize) -> Vec<(u32, Found)> {
        let lq = q.trim().to_lowercase();
        if lq.len() < 2 {
            return Vec::new();
        }
        let first = lq.split_whitespace().next().unwrap_or(&lq).to_string();
        let Ok(entries) = ENTRIES.read() else {
            return Vec::new();
        };
        let mut hits: Vec<(u32, &Entry)> = entries
            .iter()
            .filter(|e| e.lower.contains(&first))
            .filter_map(|e| score(&lq, &e.lower).map(|s| (s, e)))
            .collect();
        hits.sort_by_key(|(s, e)| (std::cmp::Reverse(*s), e.lower.len()));
        hits.into_iter()
            .take(limit)
            .filter_map(|(s, e)| file_found(&e.path).map(|f| (s.saturating_sub(100), f)))
            .collect()
    }
}

// ---------- Browser tabs ----------

#[derive(Default)]
struct TabCache {
    at: Option<Instant>,
    /// (window, browser name, tab titles)
    windows: Vec<(isize, String, Vec<String>)>,
}

impl TabCache {
    fn refresh(&mut self, browsers: &[(isize, String)]) {
        let same = browsers.len() == self.windows.len()
            && browsers
                .iter()
                .all(|(h, _)| self.windows.iter().any(|(w, _, _)| w == h));
        if same
            && self
                .at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(4))
        {
            return;
        }
        self.windows = browsers
            .iter()
            .map(|(h, name)| (*h, name.clone(), tab_titles(*h).unwrap_or_default()))
            .collect();
        self.at = Some(Instant::now());
    }
}

fn automation() -> windows::core::Result<IUIAutomation> {
    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
}

fn tab_items(hwnd: isize) -> windows::core::Result<Vec<IUIAutomationElement>> {
    unsafe {
        let uia = automation()?;
        let root = uia.ElementFromHandle(crate::util::isize_to_hwnd(hwnd))?;
        let value = windows::Win32::System::Variant::VARIANT::from(UIA_TabItemControlTypeId.0);
        let cond = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &value)?;
        let all = root.FindAll(TreeScope_Descendants, &cond)?;
        let n = all.Length()?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            out.push(all.GetElement(i)?);
        }
        Ok(out)
    }
}

fn tab_titles(hwnd: isize) -> windows::core::Result<Vec<String>> {
    let mut out = Vec::new();
    for t in tab_items(hwnd)? {
        let name = unsafe { t.CurrentName() }
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();
        let name = clean_tab_title(&name);
        if !name.is_empty() {
            out.push(name);
        }
    }
    Ok(out)
}

/// Chromium adds " - Memory usage - 120 MB" and similar to tab names.
fn clean_tab_title(name: &str) -> String {
    let mut s = name.trim();
    for marker in [
        " - Memory usage",
        " - High memory usage",
        " - Audio playing",
        " - Muted",
    ] {
        if let Some(i) = s.find(marker) {
            s = &s[..i];
        }
    }
    s.trim().to_string()
}

fn select_tab(hwnd: isize, title: &str) -> windows::core::Result<()> {
    for t in tab_items(hwnd)? {
        let name = unsafe { t.CurrentName() }
            .map(|b| String::from_utf16_lossy(&b))
            .unwrap_or_default();
        if clean_tab_title(&name) != title {
            continue;
        }
        unsafe {
            if let Ok(p) = t.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            ) {
                return p.Select();
            }
            if let Ok(p) = t.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                UIA_LegacyIAccessiblePatternId,
            ) {
                return p.DoDefaultAction();
            }
            if let Ok(p) = t.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                return p.Invoke();
            }
        }
        break;
    }
    Ok(())
}
