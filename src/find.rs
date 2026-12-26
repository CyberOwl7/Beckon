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

use crate::search::{fold, score};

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
    /// A Settings page, Control Panel task or system tool.
    Setting {
        /// An address (`ms-settings:display`) or a command line.
        uri: String,
        name: String,
        /// "Settings", "Control Panel" or "Tool".
        kind: &'static str,
    },
    /// A calculator or unit-conversion answer; opening it copies `value`.
    Answer { expr: String, value: String },
}

/// The calculator answer for `q`, if it is a sum or a conversion. It ranks
/// above everything else.
pub fn answer(q: &str) -> Option<(u32, Found)> {
    crate::calc::answer(q).map(|(expr, value)| (10_000, Found::Answer { expr, value }))
}

impl Found {
    pub fn title(&self) -> &str {
        match self {
            Found::File { name, .. } => name,
            Found::Tab { title, .. } => title,
            Found::Setting { name, .. } => name,
            Found::Answer { value, .. } => value,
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
            Found::Setting { kind, .. } => (*kind).into(),
            Found::Answer { expr, .. } => expr.clone(),
        }
    }

    /// What to add to its score for how often it was opened and how lately.
    pub fn boost(&self) -> u32 {
        match self {
            Found::File { path, .. } => crate::learn::boost_since(path, recent::opened_at(path)),
            Found::Setting { uri, .. } => crate::learn::boost(uri),
            Found::Tab { .. } => crate::rank::TAB,
            Found::Answer { .. } => 0,
        }
    }

    /// Whether it is the same thing: both indexes list a file, but may not
    /// spell its path alike.
    fn same(&self, other: &Found) -> bool {
        match (self, other) {
            (Found::File { path: a, .. }, Found::File { path: b, .. }) => a.eq_ignore_ascii_case(b),
            _ => self == other,
        }
    }

    /// Segoe Fluent Icons glyph for results without a real icon.
    pub fn glyph(&self) -> char {
        match self {
            Found::File { folder: true, .. } => '\u{E8B7}',
            Found::File { .. } => '\u{E8A5}',
            Found::Tab { .. } => '\u{E774}',
            Found::Setting { kind: "Tool", .. } => '\u{E90F}',
            Found::Setting {
                kind: "Control Panel",
                ..
            } => '\u{E80F}',
            Found::Setting { .. } => '\u{E713}',
            Found::Answer { .. } => '\u{E8EF}',
        }
    }

    /// Opens a file, switches to a tab or opens a Settings page. Call on the UI thread.
    pub fn open(&self) {
        match self {
            Found::Answer { value, .. } => crate::textbox::set_clipboard(value),
            Found::File { path, .. } => {
                crate::learn::opened(path);
                crate::apps::open(path);
            }
            Found::Setting { uri, .. } => {
                crate::learn::opened(uri);
                open_setting(uri);
            }
            Found::Tab { hwnd, title, .. } => {
                crate::winlist::activate(crate::util::isize_to_hwnd(*hwnd));
                // Not on the search worker: it may still be looking for files.
                let (hwnd, title) = (*hwnd, title.clone());
                let _ =
                    std::thread::Builder::new()
                        .name("beckon-tab".into())
                        .spawn(move || unsafe {
                            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                            if let Err(e) = select_tab(hwnd, &title) {
                                tracing::warn!("could not switch to the tab: {e}");
                            }
                            CoUninitialize();
                        });
            }
        }
    }
}

fn shorten_home(p: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(home) if !home.is_empty() => match crate::util::strip_prefix_ci(p, &home) {
            Some(rest) => format!("~{rest}"),
            None => p.to_string(),
        },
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
    (
        "Focus",
        "focus assist do not disturb",
        "ms-settings:quiethours",
    ),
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
    ("Touchpad", "gestures trackpad", TOUCHPAD),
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
    ("Fonts", "font folder", "ms-settings:fonts"),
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
    (
        "Voice access",
        "speech recognition dictation voice typing",
        "ms-settings:easeofaccess-speechrecognition",
    ),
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

/// More Settings pages, with the words people search for.
const MORE_SETTINGS: &[(&str, &str, &str)] = &[
    (
        "Scale and resolution",
        "dpi scaling resolution size text bigger",
        "ms-settings:display",
    ),
    (
        "Advanced display",
        "refresh rate hz monitor info",
        "ms-settings:advanceddisplay",
    ),
    (
        "HDR",
        "hdr high dynamic range auto hdr",
        "ms-settings:display-hdr",
    ),
    (
        "Sound devices",
        "output input speakers headphones microphone",
        "ms-settings:sound-devices",
    ),
    (
        "Microphone properties",
        "mic input level",
        "ms-settings:sound-defaultinputproperties",
    ),
    (
        "Speaker properties",
        "output spatial sound",
        "ms-settings:sound-defaultoutputproperties",
    ),
    (
        "Battery saver",
        "battery energy saver",
        "ms-settings:batterysaver",
    ),
    (
        "Storage",
        "disk space drives cleanup",
        "ms-settings:storagesense",
    ),
    (
        "Disks and volumes",
        "partition drive format",
        "ms-settings:disksandvolumes",
    ),
    ("Nearby sharing", "share files", "ms-settings:crossdevice"),
    (
        "Snap windows",
        "snap layouts multitasking",
        "ms-settings:multitasking",
    ),
    (
        "Activation",
        "license product key",
        "ms-settings:activation",
    ),
    (
        "Projecting to this PC",
        "miracast wireless display",
        "ms-settings:project",
    ),
    ("Cameras", "webcam camera", "ms-settings:camera"),
    (
        "Devices",
        "connected devices usb",
        "ms-settings:connecteddevices",
    ),
    ("Mobile devices", "phone link", "ms-settings:mobile-devices"),
    ("USB", "usb notifications", "ms-settings:usb"),
    (
        "Ethernet",
        "wired lan network adapter",
        "ms-settings:network-ethernet",
    ),
    (
        "Advanced network settings",
        "adapters reset network",
        "ms-settings:network-advancedsettings",
    ),
    ("Dial-up", "modem", "ms-settings:network-dialup"),
    (
        "Data usage",
        "network usage metered",
        // Windows 11 keeps it in here: "datausage" only opens Network & internet.
        "ms-settings:network-advancedsettings",
    ),
    (
        "Wallpaper",
        "background desktop picture slideshow",
        "ms-settings:personalization-background",
    ),
    (
        "Accent color",
        "colour dark mode light mode transparency",
        "ms-settings:colors",
    ),
    (
        "Dark mode",
        "dark theme light mode colour",
        "ms-settings:colors",
    ),
    (
        "Touch keyboard",
        "on-screen keyboard",
        "ms-settings:personalization-textinput",
    ),
    ("Device usage", "personalize", "ms-settings:deviceusage"),
    (
        "Text input",
        "ime emoji",
        "ms-settings:personalization-textinput",
    ),
    (
        "Installed apps",
        "uninstall programs remove software",
        "ms-settings:appsfeatures",
    ),
    (
        "Advanced app settings",
        "app execution aliases install from",
        "ms-settings:advanced-apps",
    ),
    (
        "Default browser",
        "browser default apps",
        "ms-settings:defaultapps",
    ),
    ("Offline maps", "maps", "ms-settings:maps"),
    (
        "Apps for websites",
        "links open with",
        "ms-settings:appsforwebsites",
    ),
    ("Video playback", "hdr video", "ms-settings:videoplayback"),
    (
        "Startup apps",
        "autostart startup programs run at login",
        "ms-settings:startupapps",
    ),
    ("Windows backup", "backup onedrive", "ms-settings:backup"),
    ("Family", "family safety", "ms-settings:family-group"),
    (
        "Access work or school",
        "work account",
        "ms-settings:workplace",
    ),
    ("Passkeys", "passkey", "ms-settings:savedpasskeys"),
    (
        "Language",
        "language display keyboard layout",
        "ms-settings:regionlanguage",
    ),
    (
        "Region",
        "region format country",
        "ms-settings:regionformatting",
    ),
    ("Keyboard", "keyboard input", "ms-settings:devices-keyboard"),
    (
        "Captures",
        "game dvr recording clips",
        "ms-settings:gaming-gamedvr",
    ),
    (
        "Text size",
        "font size bigger text",
        "ms-settings:easeofaccess-display",
    ),
    (
        "Visual effects",
        "animations transparency scrollbars",
        "ms-settings:easeofaccess-visualeffects",
    ),
    (
        "Text cursor",
        "caret cursor thickness",
        "ms-settings:easeofaccess-cursor",
    ),
    (
        "Color filters",
        "colour blind filters",
        "ms-settings:easeofaccess-colorfilter",
    ),
    (
        "Contrast themes",
        "high contrast",
        "ms-settings:easeofaccess-highcontrast",
    ),
    (
        "Live captions",
        "captions subtitles",
        "ms-settings:easeofaccess-closedcaptioning",
    ),
    (
        "Mono audio",
        "audio accessibility",
        "ms-settings:easeofaccess-audio",
    ),
    (
        "Sticky keys",
        "filter keys toggle keys accessibility keyboard",
        "ms-settings:easeofaccess-keyboard",
    ),
    (
        "Mouse keys",
        "accessibility mouse",
        "ms-settings:easeofaccess-mouse",
    ),
    (
        "Eye control",
        "eye tracker",
        "ms-settings:easeofaccess-eyecontrol",
    ),
    (
        "Windows Security",
        "defender antivirus virus protection",
        "windowsdefender:",
    ),
    ("Find my device", "lost device", "ms-settings:findmydevice"),
    (
        "For developers",
        "developer mode sudo",
        "ms-settings:developers",
    ),
    (
        "Diagnostics and feedback",
        "telemetry diagnostic data",
        "ms-settings:privacy-feedback",
    ),
    (
        "App permissions",
        "permissions privacy",
        "ms-settings:privacy",
    ),
    (
        "Search permissions",
        "safe search cloud search",
        "ms-settings:search-permissions",
    ),
    (
        "Searching Windows",
        "indexer index search locations",
        "ms-settings:cortana-windowssearch",
    ),
    (
        "Delivery Optimization",
        "update downloads peers",
        "ms-settings:delivery-optimization",
    ),
    (
        "Advanced options (Windows Update)",
        "active hours restart update",
        "ms-settings:windowsupdate-options",
    ),
    (
        "Update history",
        "installed updates",
        "ms-settings:windowsupdate-history",
    ),
    (
        "Windows Insider Program",
        "insider preview builds",
        "ms-settings:windowsinsider",
    ),
    (
        "Optional updates",
        "drivers updates",
        "ms-settings:windowsupdate-optionalupdates",
    ),
    (
        "Power mode",
        "best performance balanced power plan",
        "ms-settings:powersleep",
    ),
    (
        "Screen and sleep",
        "sleep timeout display off",
        "ms-settings:powersleep",
    ),
    (
        "Notifications from apps",
        "toasts banners",
        "ms-settings:notifications",
    ),
    (
        "Do not disturb",
        "dnd quiet hours focus",
        "ms-settings:notifications",
    ),
    (
        "Mouse",
        "pointer speed scroll mouse buttons",
        "ms-settings:mousetouchpad",
    ),
    (
        "Mouse pointer",
        "cursor size colour",
        "ms-settings:easeofaccess-mousepointer",
    ),
    (
        "Sign-in options",
        "pin windows hello password fingerprint face",
        "ms-settings:signinoptions",
    ),
    (
        "Dynamic lock",
        "lock when away bluetooth phone",
        "ms-settings:signinoptions-dynamiclock",
    ),
    ("Time", "time zone clock sync", "ms-settings:dateandtime"),
    ("Taskbar", "taskbar behaviors", "ms-settings:taskbar"),
    (
        "Start",
        "start menu folders",
        "ms-settings:personalization-start",
    ),
    (
        "Recommendations and offers",
        "ads tips suggestions",
        "ms-settings:privacy-general",
    ),
];

/// Control Panel applets and system tools (name, words, command line).
const TOOLS: &[(&str, &str, &str, &str)] = &[
    (
        "Control Panel",
        "classic control panel",
        "control.exe",
        "Tool",
    ),
    (
        "Device Manager",
        "drivers hardware devices",
        "devmgmt.msc",
        "Tool",
    ),
    (
        "Disk Management",
        "partition format volumes",
        "diskmgmt.msc",
        "Tool",
    ),
    ("Services", "windows services", "services.msc", "Tool"),
    ("Event Viewer", "logs events errors", "eventvwr.msc", "Tool"),
    ("Task Scheduler", "scheduled tasks", "taskschd.msc", "Tool"),
    ("Computer Management", "manage", "compmgmt.msc", "Tool"),
    ("Registry Editor", "regedit registry", "regedit.exe", "Tool"),
    (
        "Task Manager",
        "processes performance",
        "taskmgr.exe",
        "Tool",
    ),
    (
        "Safely remove hardware",
        "eject usb drive unplug",
        "rundll32.exe shell32.dll,Control_RunDLL hotplug.dll",
        "Tool",
    ),
    (
        "Resource Monitor",
        "resmon performance",
        "resmon.exe",
        "Tool",
    ),
    ("Performance Monitor", "perfmon", "perfmon.exe", "Tool"),
    (
        "System Information",
        "msinfo hardware specs",
        "msinfo32.exe",
        "Tool",
    ),
    (
        "System Configuration",
        "msconfig boot",
        "msconfig.exe",
        "Tool",
    ),
    ("Group Policy", "gpedit policy", "gpedit.msc", "Tool"),
    ("Local Security Policy", "secpol", "secpol.msc", "Tool"),
    (
        "Windows Firewall",
        "firewall advanced security",
        "wf.msc",
        "Tool",
    ),
    (
        "Disk Cleanup",
        "cleanmgr free space",
        "cleanmgr.exe",
        "Tool",
    ),
    (
        "Defragment and Optimize Drives",
        "defrag trim",
        "dfrgui.exe",
        "Tool",
    ),
    ("Character Map", "symbols charmap", "charmap.exe", "Tool"),
    ("On-Screen Keyboard", "osk keyboard", "osk.exe", "Tool"),
    ("DirectX Diagnostic Tool", "dxdiag", "dxdiag.exe", "Tool"),
    (
        "Windows Memory Diagnostic",
        "ram memory test",
        "mdsched.exe",
        "Tool",
    ),
    ("ODBC Data Sources", "odbc", "odbcad32.exe", "Tool"),
    ("Certificates", "certmgr", "certmgr.msc", "Tool"),
    (
        "Local Users and Groups",
        "lusrmgr users",
        "lusrmgr.msc",
        "Tool",
    ),
    (
        "User Accounts",
        "netplwiz automatic login users",
        "netplwiz.exe",
        "Control Panel",
    ),
    (
        "Credential Manager",
        "passwords saved credentials",
        "control.exe /name Microsoft.CredentialManager",
        "Control Panel",
    ),
    (
        "System Properties",
        "computer name advanced system settings",
        "SystemPropertiesAdvanced.exe",
        "Control Panel",
    ),
    (
        "Environment Variables",
        "path env variables",
        "rundll32.exe sysdm.cpl,EditEnvironmentVariables",
        "Control Panel",
    ),
    (
        "Performance Options",
        "visual effects virtual memory pagefile",
        "SystemPropertiesPerformance.exe",
        "Control Panel",
    ),
    (
        "System Protection",
        "restore point system restore",
        "SystemPropertiesProtection.exe",
        "Control Panel",
    ),
    (
        "Remote settings",
        "remote assistance",
        "SystemPropertiesRemote.exe",
        "Control Panel",
    ),
    (
        "Network Connections",
        "adapters ncpa ethernet wifi adapter",
        "control.exe ncpa.cpl",
        "Control Panel",
    ),
    (
        "Network and Sharing Center",
        "sharing network",
        "control.exe /name Microsoft.NetworkAndSharingCenter",
        "Control Panel",
    ),
    (
        "Sound (Control Panel)",
        "playback recording mmsys audio devices",
        "control.exe mmsys.cpl",
        "Control Panel",
    ),
    (
        "Mouse properties",
        "pointer double-click speed main.cpl",
        "control.exe main.cpl",
        "Control Panel",
    ),
    (
        "Keyboard properties",
        "repeat rate cursor blink",
        "control.exe main.cpl,@1",
        "Control Panel",
    ),
    (
        "Power Options",
        "power plan high performance lid",
        "control.exe powercfg.cpl",
        "Control Panel",
    ),
    (
        "Programs and Features",
        "uninstall appwiz programs",
        "control.exe appwiz.cpl",
        "Control Panel",
    ),
    (
        "Windows Features",
        "optional features turn windows features on off hyper-v wsl",
        "OptionalFeatures.exe",
        "Control Panel",
    ),
    (
        "Screen saver",
        "screensaver screen saver lock timeout",
        "rundll32.exe shell32.dll,Control_RunDLL desk.cpl,screensaver,@screensaver",
        "Control Panel",
    ),
    (
        "Desktop icons",
        "this pc recycle bin icons",
        "rundll32.exe shell32.dll,Control_RunDLL desk.cpl,,0",
        "Control Panel",
    ),
    (
        "Date and Time (Control Panel)",
        "timedate clock",
        "control.exe timedate.cpl",
        "Control Panel",
    ),
    (
        "Region (Control Panel)",
        "intl formats",
        "control.exe intl.cpl",
        "Control Panel",
    ),
    (
        "Internet Options",
        "inetcpl proxy ie",
        "control.exe inetcpl.cpl",
        "Control Panel",
    ),
    (
        "Folder Options",
        "file explorer options hidden files extensions",
        "control.exe folders",
        "Control Panel",
    ),
    (
        "Indexing Options",
        "search index",
        "control.exe srchadmin.dll",
        "Control Panel",
    ),
    (
        "Color Management",
        "icc profile colour",
        "colorcpl.exe",
        "Control Panel",
    ),
    (
        "Devices and Printers",
        "printers devices",
        // "control.exe printers" opens Settings instead.
        "shell:::{A8A91A66-3A7D-4424-8D24-04E180695C7A}",
        "Control Panel",
    ),
    (
        "Recovery (Control Panel)",
        "restore recovery drive",
        "control.exe /name Microsoft.Recovery",
        "Control Panel",
    ),
    (
        "Backup and Restore (Windows 7)",
        "backup restore",
        "control.exe /name Microsoft.BackupAndRestore",
        "Control Panel",
    ),
    (
        "File History",
        "backup history",
        "control.exe /name Microsoft.FileHistory",
        "Control Panel",
    ),
    (
        "Security and Maintenance",
        "action center maintenance",
        "control.exe wscui.cpl",
        "Control Panel",
    ),
    (
        "Windows Tools",
        "administrative tools",
        "control.exe admintools",
        "Control Panel",
    ),
    (
        "Game Controllers",
        "joystick gamepad joy.cpl",
        "control.exe joy.cpl",
        "Control Panel",
    ),
    (
        "Phone and Modem",
        "telephon",
        "control.exe telephon.cpl",
        "Control Panel",
    ),
    (
        "Ease of Access Center",
        "accessibility",
        "control.exe /name Microsoft.EaseOfAccessCenter",
        "Control Panel",
    ),
    (
        "Sync Center",
        "offline files",
        "control.exe /name Microsoft.SyncCenter",
        "Control Panel",
    ),
    (
        "Storage Spaces",
        "storage pool",
        "control.exe /name Microsoft.StorageSpaces",
        "Control Panel",
    ),
    (
        "BitLocker",
        "drive encryption",
        "control.exe /name Microsoft.BitLockerDriveEncryption",
        "Control Panel",
    ),
    (
        "Mail (Outlook)",
        "mail profiles",
        "control.exe mlcfg32.cpl",
        "Control Panel",
    ),
];

/// Windows' own list of Control Panel tasks (the "All Tasks" folder):
/// (name, command line), read once in the background.
static TASKS: RwLock<Vec<(String, String)>> = RwLock::new(Vec::new());
static TASKS_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn load_tasks() {
    if TASKS_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("beckon-tasks".into())
        .spawn(|| {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            match crate::cpltasks::read() {
                Ok(list) => {
                    if let Ok(mut t) = TASKS.write() {
                        *t = list;
                    }
                }
                Err(e) => tracing::warn!("control panel tasks not read: {e}"),
            }
        });
}

/// Opens a Settings page, or runs a tool's or Control Panel task's command line.
fn open_setting(uri: &str) {
    let (program, args) = crate::cpltasks::split(uri);
    crate::apps::run(program, args);
}

const TOUCHPAD: &str = "ms-settings:devices-touchpad";

fn has_touchpad() -> bool {
    use windows::Win32::UI::Controls::{POINTER_DEVICE_INFO, POINTER_DEVICE_TYPE_TOUCH_PAD};
    use windows::Win32::UI::Input::Pointer::GetPointerDevices;
    let mut n = 0u32;
    if unsafe { GetPointerDevices(&mut n, None) }.is_err() || n == 0 {
        return false;
    }
    let mut devices = vec![POINTER_DEVICE_INFO::default(); n as usize];
    unsafe { GetPointerDevices(&mut n, Some(devices.as_mut_ptr())) }.is_ok()
        && devices
            .iter()
            .take(n as usize)
            .any(|d| d.pointerDeviceType == POINTER_DEVICE_TYPE_TOUCH_PAD)
}

/// Matches a name (full weight) and its extra words (a bit less, and not for
/// single letters). Every word of the query must appear somewhere.
pub fn setting_score(q: &str, name: &str, words: &str) -> Option<u32> {
    // The page of just that name comes before apps and pins that only start
    // with it ("sound": Sound, then SoundCraft), unless those are used more.
    // One that starts with it stays ahead of apps with it further on in
    // their name (see `score_app`).
    let typed = fold(q.trim());
    let extra = match fold(name).strip_prefix(&*typed) {
        Some("") => 70,
        Some(_) => 30,
        None => 0,
    };
    let by_name = score(q, name).map(|s| s + extra);
    let by_word = (q.trim().len() > 1)
        .then(|| {
            let hay = format!("{name} {words}");
            let hay = fold(&hay);
            let all = fold(q).split_whitespace().all(|w| hay.contains(w));
            if all {
                Some(score(q, words).unwrap_or(700).max(700) - 150)
            } else {
                score(q, words).filter(|s| *s >= 600).map(|s| s - 200)
            }
        })
        .flatten();
    by_name.max(by_word)
}

/// Settings pages, Control Panel tasks and tools that match, best first.
pub fn settings(q: &str) -> Vec<(u32, Found)> {
    load_tasks();
    if q.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(u32, Found)> = Vec::new();
    let shell_mode = crate::shell::active();
    let mut push = |s: u32, name: &str, uri: &str, kind: &'static str| {
        let (uri, kind) = if shell_mode {
            match crate::cpltasks::without_explorer(uri) {
                Some(page) if page != uri => (page, "Settings"),
                Some(_) => (uri, kind),
                None => return,
            }
        } else {
            (uri, kind)
        };
        // One entry per name (the best one).
        if let Some(e) = out
            .iter_mut()
            .find(|(_, f)| f.title().eq_ignore_ascii_case(name))
        {
            if s > e.0 {
                e.0 = s;
            }
            return;
        }
        out.push((
            s,
            Found::Setting {
                uri: uri.to_string(),
                name: name.to_string(),
                kind,
            },
        ));
    };
    for (name, words, uri) in SETTINGS.iter().chain(MORE_SETTINGS) {
        if let Some(s) = setting_score(q, name, words) {
            if *uri == TOUCHPAD && !has_touchpad() {
                continue; // Settings has no such page then
            }
            push(s, name, uri, "Settings");
        }
    }
    for (name, words, cmd, kind) in TOOLS {
        if let Some(s) = setting_score(q, name, words) {
            // Some come only with other editions of Windows, or with Office.
            if crate::cpltasks::leads_nowhere(cmd) {
                continue;
            }
            push(s, name, cmd, kind);
        }
    }
    if let Ok(tasks) = TASKS.read() {
        for (name, cmd) in tasks.iter() {
            // Task names are full sentences: match on their words, a little lower.
            if let Some(s) = setting_score(q, name, "") {
                push(s.saturating_sub(30), name, cmd, "Control Panel");
            }
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out.truncate(6);
    out
}

// ---------- Worker ----------

struct Request {
    gen: u64,
    query: String,
    notify: isize,
    browsers: Vec<(isize, String)>,
    files: bool,
    tabs: bool,
}

static GEN: AtomicU64 = AtomicU64::new(0);
/// What the worker has found.
struct Results {
    /// The search it is for.
    gen: u64,
    found: Vec<(u32, Found)>,
    /// Nothing more is coming.
    complete: bool,
}

static RESULTS: Mutex<Results> = Mutex::new(Results {
    gen: 0,
    found: Vec::new(),
    complete: true,
});
static WORKER: OnceLock<Mutex<Sender<Request>>> = OnceLock::new();

fn worker() -> Option<Sender<Request>> {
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
            *r = Results {
                gen,
                found: Vec::new(),
                complete: true,
            };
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
        let _ = tx.send(Request {
            gen,
            query: q.to_string(),
            notify: notify.0 as isize,
            browsers,
            files,
            tabs,
        });
    }
    gen
}

/// Puts what search `gen` found so far into `found`. Until that is all, what
/// was kept from the search before stays (see `keep_matching`). False if there
/// is nothing from it.
pub fn take_results(gen: u64, found: &mut Vec<(u32, Found)>) -> bool {
    let Ok(r) = RESULTS.lock() else { return false };
    if r.gen != gen {
        return false;
    }
    *found = if r.complete {
        r.found.clone()
    } else {
        merged(&[&r.found, found])
    };
    true
}

/// Something else is typed: of what the last search `found`, what fits that
/// too stays until the new search answers, so the list doesn't blink.
pub fn keep_matching(found: &mut Vec<(u32, Found)>, q: &str) {
    if q.is_empty() {
        found.clear();
        return;
    }
    found.retain_mut(|(s, f)| match score(q, f.title()) {
        Some(new) => {
            *s = match f {
                Found::File { .. } => new.saturating_sub(FILE_BEHIND),
                _ => new,
            };
            true
        }
        None => false,
    });
    found.sort_by_key(|x| std::cmp::Reverse(x.0));
}

/// Files come a little after apps and tabs that fit as well.
const FILE_BEHIND: u32 = 100;

/// Gets search ready in the background. The file index is not built here:
/// a search rebuilds it anyway once it is over a minute old, so building
/// it at startup only cost disk time and memory until the first search.
pub fn warm_up() {
    load_tasks();
}

fn run(rx: Receiver<Request>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut tabs = TabCache::default();
    let mut files: Option<index::Index> = None;
    loop {
        // Ten minutes without a search: the file index (several MB) and the
        // tab lists are given back until the next one.
        let mut req = match rx.recv_timeout(Duration::from_secs(600)) {
            Ok(req) => req,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if files.take().is_some() {
                    tracing::info!("file index dropped (no search for a while)");
                }
                tabs = TabCache::default();
                match rx.recv() {
                    Ok(req) => req,
                    Err(_) => return,
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        // Only the newest search matters.
        while let Ok(next) = rx.try_recv() {
            req = next;
        }
        handle(req, &mut tabs, &mut files);
    }
}

fn handle(req: Request, tabs: &mut TabCache, index: &mut Option<index::Index>) {
    let asked = Instant::now();
    // Quick answers first: each slower source adds to what is shown.
    let ask_index = |ix: &Option<index::Index>| {
        ix.as_ref()
            .map(|ix| index::search(ix, &req.query, 12))
            .unwrap_or_default()
    };
    let mut sent = None;
    let recent = if req.files {
        recent::search(&req.query, 6)
    } else {
        Vec::new()
    };
    let mut own = Vec::new();
    if req.files {
        own = ask_index(index);
        publish(&req, &mut sent, &[&recent, &own], false);
    }
    let mut tabs_found = Vec::new();
    if req.tabs {
        tabs.refresh(&req.browsers);
        tabs_found = matching_tabs(tabs, &req.query);
    }
    if stale(req.gen) {
        return;
    }
    if !req.files {
        publish(&req, &mut sent, &[&tabs_found], true);
        return;
    }
    publish(&req, &mut sent, &[&tabs_found, &recent, &own], false);
    // Beckon's own index is built again when it is over a minute old (about
    // a second), so files made since then are found. Before Windows Search,
    // which can take three. Not while somebody types: the next search would
    // have to wait for it.
    if index.as_ref().is_none_or(|ix| ix.older_than(INDEX_AGE)) {
        while index.is_some() && asked.elapsed() < Duration::from_millis(400) {
            if stale(req.gen) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if stale(req.gen) {
            return;
        }
        index::refresh_if_older(index, INDEX_AGE);
        own = ask_index(index);
        publish(&req, &mut sent, &[&tabs_found, &recent, &own], false);
    }
    if stale(req.gen) {
        return;
    }
    let windows = windows_search(&req.query, req.gen, 12).unwrap_or_else(|e| {
        tracing::debug!("Windows Search query failed: {e}");
        Vec::new()
    });
    publish(
        &req,
        &mut sent,
        &[&tabs_found, &recent, &own, &windows],
        true,
    );
}

/// How old Beckon's own file index may get before a search builds it again.
const INDEX_AGE: Duration = Duration::from_secs(60);

fn matching_tabs(tabs: &TabCache, query: &str) -> Vec<(u32, Found)> {
    let mut out = Vec::new();
    for (hwnd, browser, titles) in &tabs.windows {
        let mut seen: Vec<&String> = Vec::new();
        for t in titles {
            // The same tab can show up twice in the UI tree.
            if seen.contains(&t) {
                continue;
            }
            seen.push(t);
            if let Some(s) = score(query, t) {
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
    out
}

/// `lists` as one, best first. What two lists have in common is taken from
/// the earlier one.
fn merged(lists: &[&[(u32, Found)]]) -> Vec<(u32, Found)> {
    let mut out: Vec<(u32, Found)> = Vec::new();
    for (i, list) in lists.iter().enumerate() {
        for f in list.iter() {
            if !lists[..i]
                .iter()
                .any(|l| l.iter().any(|(_, x)| x.same(&f.1)))
            {
                out.push(f.clone());
            }
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out
}

/// Hands what was found so far to the menu that asked, unless it has just
/// that already (`sent`) or asked for something else meanwhile. The last,
/// `complete` one always goes out.
fn publish(
    req: &Request,
    sent: &mut Option<Vec<(u32, Found)>>,
    lists: &[&[(u32, Found)]],
    complete: bool,
) {
    let out = merged(lists);
    // The last one always goes: with it, what was kept from before goes.
    if !complete && (sent.as_ref() == Some(&out) || (sent.is_none() && out.is_empty())) {
        return;
    }
    if let Ok(mut r) = RESULTS.lock() {
        if stale(req.gen) {
            return;
        }
        *r = Results {
            gen: req.gen,
            found: out.clone(),
            complete,
        };
    }
    *sent = Some(out);
    unsafe {
        let _ = PostMessageW(
            Some(crate::util::isize_to_hwnd(req.notify)),
            WM_BECKON_FOUND,
            WPARAM(req.gen as usize),
            LPARAM(0),
        );
    }
}

fn stale(gen: u64) -> bool {
    GEN.load(Ordering::SeqCst) != gen
}

// ---------- Files: Windows Search ----------

/// None for one that is gone: both indexes can still list it for a while.
fn file_found(path: &Path) -> Option<Found> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    if path.symlink_metadata().is_err_and(|e| gone(&e)) {
        return None;
    }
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
            out.push((s.saturating_sub(FILE_BEHIND), f));
        }
    }
    Ok(out)
}

// ---------- Files: opened lately ----------

/// Files opened lately in any app, from the shortcuts Windows keeps of them in
/// its Recent folder (none if that is off in Settings). Only read, never kept.
mod recent {
    use super::*;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// When the files found so far were opened last (Unix time), by their
    /// lower-case path.
    static OPENED: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

    /// When Windows says that `path` was opened last; 0 if it isn't known.
    pub fn opened_at(path: &str) -> u64 {
        let opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
        opened
            .as_ref()
            .and_then(|o| o.get(&path.to_lowercase()).copied())
            .unwrap_or(0)
    }

    /// The lately opened files whose names fit `q`. Needs COM.
    pub fn search(q: &str, limit: usize) -> Vec<(u32, Found)> {
        if q.chars().count() < 2 {
            return Vec::new(); // as the index
        }
        let folder = crate::startmenu::folder(&FOLDERID_Recent);
        let Some(files) = folder.and_then(|f| std::fs::read_dir(f).ok()) else {
            return Vec::new();
        };
        // The shortcut of "notes.txt" is "notes.txt.lnk".
        let mut hits: Vec<(u32, u64, PathBuf)> = files
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let s = score(q, &crate::pins::shortcut_name(&name)?)?;
                let at = e
                    .metadata()
                    .ok()?
                    .modified()
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let at = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                Some((s, at, e.path()))
            })
            .collect();
        hits.sort_by_key(|(s, at, _)| std::cmp::Reverse((*s, *at)));
        hits.into_iter()
            .filter_map(|(_, at, lnk)| {
                let target = crate::jumplist::shortcut(&lnk)?.target;
                // Asking an unplugged network drive can take seconds.
                if crate::pins::slow_dir::may_be_slow(&target) {
                    return None;
                }
                let found = file_found(Path::new(&target))?;
                let s = score(q, found.title())?;
                let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
                let opened = opened.get_or_insert_with(HashMap::new);
                if opened.len() > 1000 {
                    opened.clear();
                }
                opened.insert(target.to_lowercase(), at);
                Some((s.saturating_sub(FILE_BEHIND), found))
            })
            .take(limit)
            .collect()
    }
}

// ---------- Files: Beckon's own index ----------

mod index {
    use super::*;

    /// One file or folder: where its name sits in the index's two name
    /// blobs, and which folder it is in. 16 bytes; the old entry held two
    /// separately allocated strings (the name and the whole path), about
    /// ten times as much for the 150,000 entries the index can hold.
    struct Entry {
        dir: u32,
        name: u32,
        lower: u32,
        name_len: u16,
        lower_len: u16,
    }

    pub struct Index {
        built: Instant,
        /// Every folder that has entries, once.
        dirs: Vec<PathBuf>,
        /// Every name as it is on disk, one after the other.
        names: String,
        /// The same names as search compares them (see `fold`).
        lower: String,
        entries: Vec<Entry>,
    }

    impl Index {
        pub fn older_than(&self, age: Duration) -> bool {
            self.built.elapsed() >= age
        }
        fn name(&self, e: &Entry) -> &str {
            &self.names[e.name as usize..e.name as usize + e.name_len as usize]
        }
        fn lower(&self, e: &Entry) -> &str {
            &self.lower[e.lower as usize..e.lower as usize + e.lower_len as usize]
        }
        fn path(&self, e: &Entry) -> PathBuf {
            self.dirs[e.dir as usize].join(self.name(e))
        }
    }

    const MAX: usize = 150_000;

    fn roots() -> Vec<PathBuf> {
        // Asked from Windows: people move these to another drive.
        let mut out: Vec<PathBuf> = [
            &FOLDERID_Desktop,
            &FOLDERID_Documents,
            &FOLDERID_Downloads,
            &FOLDERID_Pictures,
            &FOLDERID_Music,
            &FOLDERID_Videos,
        ]
        .into_iter()
        .filter_map(crate::startmenu::folder)
        .collect();
        // OneDrive folders ("OneDrive", "OneDrive - Company").
        let home = std::env::var("USERPROFILE").map(std::fs::read_dir);
        if let Ok(Ok(rd)) = home {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with("OneDrive") {
                    out.push(e.path());
                }
            }
        }
        // Not from a network: too slow to list, and searches would wait while
        // that computer doesn't answer.
        out.retain(|p| !crate::pins::may_be_slow(&p.to_string_lossy()) && p.is_dir());
        outermost(out)
    }

    /// `paths` without repeats and folders inside another one of them (as
    /// Documents kept in OneDrive is).
    fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        paths.sort_by_key(|p| p.components().count());
        let mut out: Vec<PathBuf> = Vec::new();
        for p in paths {
            if !out.iter().any(|o| lower(&p).starts_with(lower(o))) {
                out.push(p);
            }
        }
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

    /// Builds the index again when it is older than `age` (or was never
    /// built, or was dropped).
    pub fn refresh_if_older(index: &mut Option<Index>, age: Duration) {
        if index.as_ref().is_none_or(|ix| ix.older_than(age)) {
            // The old index goes first, so two never exist side by side.
            *index = None;
            *index = Some(build());
        }
    }

    fn build() -> Index {
        let started = Instant::now();
        let mut ix = Index {
            built: started,
            dirs: Vec::new(),
            names: String::new(),
            lower: String::new(),
            entries: Vec::new(),
        };
        let mut stack: Vec<(PathBuf, u32)> = roots().into_iter().map(|p| (p, 0)).collect();
        while let Some((dir, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            // Listed in `dirs` when its first entry is added.
            let mut dir_at: Option<u32> = None;
            for e in rd.flatten() {
                if ix.entries.len() >= MAX {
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
                let lower = fold(&name).into_owned();
                let (Ok(name_len), Ok(lower_len), Ok(name_at), Ok(lower_at)) = (
                    u16::try_from(name.len()),
                    u16::try_from(lower.len()),
                    u32::try_from(ix.names.len()),
                    u32::try_from(ix.lower.len()),
                ) else {
                    continue;
                };
                let di = *dir_at.get_or_insert_with(|| {
                    ix.dirs.push(dir.clone());
                    (ix.dirs.len() - 1) as u32
                });
                ix.names.push_str(&name);
                ix.lower.push_str(&lower);
                ix.entries.push(Entry {
                    dir: di,
                    name: name_at,
                    lower: lower_at,
                    name_len,
                    lower_len,
                });
            }
        }
        ix.dirs.shrink_to_fit();
        ix.names.shrink_to_fit();
        ix.lower.shrink_to_fit();
        ix.entries.shrink_to_fit();
        tracing::info!(
            files = ix.entries.len(),
            kb =
                (ix.names.len() + ix.lower.len() + ix.entries.len() * std::mem::size_of::<Entry>())
                    / 1024,
            ms = started.elapsed().as_millis() as u64,
            "file index built"
        );
        ix
    }

    pub fn search(ix: &Index, q: &str, limit: usize) -> Vec<(u32, Found)> {
        let lq = fold(q.trim());
        if lq.len() < 2 {
            return Vec::new();
        }
        let first = lq.split_whitespace().next().unwrap_or(&lq).to_string();
        let mut hits: Vec<(u32, &Entry)> = ix
            .entries
            .iter()
            .filter(|e| ix.lower(e).contains(&first))
            .filter_map(|e| score(&lq, ix.lower(e)).map(|s| (s, e)))
            .collect();
        hits.sort_by_key(|(s, e)| (std::cmp::Reverse(*s), e.lower_len));
        hits.into_iter()
            .filter_map(|(s, e)| {
                file_found(&ix.path(e)).map(|f| (s.saturating_sub(FILE_BEHIND), f))
            })
            .take(limit)
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn folders_are_listed_once() {
            let paths = |list: &[&str]| -> Vec<PathBuf> { list.iter().map(Into::into).collect() };
            let found = outermost(paths(&[
                r"C:\Users\A\OneDrive\Documents",
                r"D:\Downloads",
                r"C:\Users\a\OneDrive",
                r"d:\downloads",
                r"C:\Users\A\OneDrive - Work",
            ]));
            assert_eq!(
                found,
                paths(&[
                    r"D:\Downloads",
                    r"C:\Users\a\OneDrive",
                    r"C:\Users\A\OneDrive - Work"
                ])
            );
        }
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
        // The browser's own controls only, never the page: see below.
        match tab_items_outside_page(&uia, &root) {
            Ok(found) if !found.is_empty() => return Ok(found),
            Ok(_) => tracing::debug!("no tabs found beside the page; searching the whole window"),
            Err(e) => tracing::debug!("tab walk failed ({e}); searching the whole window"),
        }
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

/// The tab items of a browser window, found by walking its controls without
/// ever entering a page. Asking for every tab item anywhere in the window
/// (what the fallback does) makes the browser walk the open page too: slow
/// on a large page, a page's own tab widgets come back as browser tabs, and
/// Chromium may switch its full accessibility support on for it. Pages are
/// "Document" controls; nothing below one is looked at. Bounded in depth and
/// in how many controls are visited.
unsafe fn tab_items_outside_page(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
) -> windows::core::Result<Vec<IUIAutomationElement>> {
    const MAX_DEPTH: u32 = 16;
    const MAX_VISITED: u32 = 4000;
    let walker = uia.ControlViewWalker()?;
    // The control type comes back with each element: one call per step.
    let cache = uia.CreateCacheRequest()?;
    cache.AddProperty(UIA_ControlTypePropertyId)?;
    let mut out = Vec::new();
    let mut visited = 0u32;
    let mut stack: Vec<(IUIAutomationElement, u32)> = vec![(root.clone(), 0)];
    while let Some((parent, depth)) = stack.pop() {
        let mut child = walker.GetFirstChildElementBuildCache(&parent, &cache).ok();
        while let Some(c) = child {
            visited += 1;
            if visited > MAX_VISITED {
                return Ok(out);
            }
            let kind = c.CachedControlType().unwrap_or_default();
            if kind == UIA_TabItemControlTypeId {
                out.push(c.clone());
            } else if kind != UIA_DocumentControlTypeId && depth < MAX_DEPTH {
                stack.push((c.clone(), depth + 1));
            }
            child = walker.GetNextSiblingElementBuildCache(&c, &cache).ok();
        }
    }
    Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page Settings can be asked for, from SystemSettings.dll of
    /// Windows 11 25H2 (26200.10251). An address it doesn't know opens
    /// Settings' home page, or nothing.
    const PAGES: &str = include_str!("settings_uris.txt");

    fn page_exists(uri: &str) -> bool {
        uri.strip_prefix("ms-settings:")
            .is_some_and(|page| page.is_empty() || PAGES.lines().any(|p| p == page))
    }

    #[test]
    fn deleted_files_are_not_found() {
        let path = std::env::temp_dir().join(format!("beckon-gone-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        assert!(file_found(&path).is_some());
        std::fs::remove_file(&path).unwrap();
        assert!(file_found(&path).is_none());
    }

    #[test]
    fn merged_results_are_sorted_and_not_repeated() {
        let f = |s: u32, name: &str| {
            let (path, name) = (format!("C:\\{name}"), name.to_string());
            let folder = false;
            (s, Found::File { path, name, folder })
        };
        let (own, windows) = ([f(5, "a"), f(9, "b")], [f(1, "a"), f(7, "c")]);
        assert_eq!(merged(&[&own, &windows]), [f(9, "b"), f(7, "c"), f(5, "a")]);
        // Nor when they spell its path differently.
        assert_eq!(merged(&[&own, &[f(1, "A")]]), [f(9, "b"), f(5, "a")]);
    }

    #[test]
    fn what_still_matches_stays_until_the_answer_is_in() {
        let f = |name: &str| {
            let (path, name) = (format!("C:\\{name}"), name.to_string());
            let folder = false;
            (0, Found::File { path, name, folder })
        };
        let names = |v: &[(u32, Found)]| -> Vec<String> {
            v.iter().map(|(_, f)| f.title().to_string()).collect()
        };
        let mut found = vec![f("my report"), f("remote"), f("report")];
        keep_matching(&mut found, "rep");
        assert_eq!(names(&found), ["report", "my report"]);
        // A first part of the answer goes on top of them, the rest replaces them.
        let gen = u64::MAX;
        *RESULTS.lock().unwrap() = Results {
            gen,
            found: vec![(2000, f("new").1)],
            complete: false,
        };
        assert!(take_results(gen, &mut found));
        assert_eq!(names(&found), ["new", "report", "my report"]);
        RESULTS.lock().unwrap().complete = true;
        assert!(take_results(gen, &mut found));
        assert_eq!(names(&found), ["new"]);
        assert!(!take_results(1, &mut found));
        keep_matching(&mut found, "");
        assert!(found.is_empty());
    }

    #[test]
    fn search_opens_settings_pages_that_exist() {
        for (name, _, uri) in SETTINGS.iter().chain(MORE_SETTINGS) {
            if uri.starts_with("ms-settings:") {
                assert!(page_exists(uri), "{name}: {uri}");
            }
        }
    }

    #[test]
    fn the_rest_of_beckon_opens_settings_pages_that_exist() {
        for source in [
            include_str!("bar.rs"),
            include_str!("footer.rs"),
            include_str!("menu.rs"),
            include_str!("mixer.rs"),
            include_str!("notes.rs"),
            include_str!("settings.rs"),
            include_str!("shellkeys.rs"),
            include_str!("start.rs"),
        ] {
            for part in source.split("\"ms-settings:").skip(1) {
                let page = part.split('"').next().unwrap_or_default();
                assert!(page_exists(&format!("ms-settings:{page}")), "{page}");
            }
        }
    }

    #[test]
    fn one_name_means_one_place() {
        // Search shows each name once, so a second place would never open.
        let mut seen: Vec<(&str, &str)> = Vec::new();
        let tools = TOOLS.iter().map(|(name, _, cmd, _)| (*name, *cmd));
        let pages = SETTINGS.iter().chain(MORE_SETTINGS);
        for (name, uri) in pages.map(|(name, _, uri)| (*name, *uri)).chain(tools) {
            if let Some((_, first)) = seen.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                assert_eq!(*first, uri, "{name}");
            }
            seen.push((name, uri));
        }
    }
}
