# Beckon

A sleek, efficient, ultrawide-friendly replacement for the Windows 11 taskbar, with a menu you summon to your mouse cursor.

- **A bar on every monitor** with your windows, pins, tray icons, clock and notifications: a compact one in the middle, a floating one, or one over the full width. It can slide away when you don't need it.
- **A menu at your pointer.** Double right-click anywhere, or right-click the empty desktop, for your windows, apps, quick settings and a search, without a trip to the edge of a wide screen.
- **A start menu and search** for apps, files, browser tabs and Windows' settings.
- **Window zones:** drag a window, click right, and drop it in its place.
- **Sound per app,** a volume mixer with every device, and rules for apps that are always too loud.
- **Alt+Tab, clipboard history, notes, profiles** and a calm mode for games.

Everything can be changed in a settings window, and the Windows taskbar comes back whenever you pause or quit Beckon.

## Get it

Download `beckon.exe` from the [latest release](https://github.com/CyberOwl7/Beckon/releases/latest), run it, and say yes when it offers to install itself. It needs Windows 11 and no admin rights. More under [Install](#install).

Windows may stop the first start with "Windows protected your PC", because Beckon has no paid certificate and few people have downloaded it. If you got it from the link above, choose **More info**, then **Run anyway**. Your browser may ask whether to keep the file, for the same reason.

The first time, a short welcome lets you pick how the bar looks, takes your pins over from the Windows taskbar, and shows the menu at the pointer. You can open it again under Settings > About and help. Without it:

1. Move the pointer to the bottom of the screen: the bar comes up.
2. Double right-click anywhere for the menu at the pointer.
3. Right-click the Beckon button on the bar for its settings, to pause or to quit.

Something went wrong? `Ctrl`+`Alt`+`Shift`+`B` brings the Windows taskbar back and pauses Beckon, and [Report a problem](#report-a-problem) makes a text file for someone who can help.

Beckon is written in Rust on Microsoft's [`windows`](https://crates.io/crates/windows) crate and is one `.exe`.

## The bar

Task buttons: click to switch to a window, click the active one to minimize it, middle-click for a new window, and right-click for a menu with the app's name and icon at the top (click it for a new window), the app's jump list (its tasks, like "New private window", and a Recent submenu with up to 10 recent files; read-only), minimize, maximize, move to the next monitor, move to another desktop, a Window submenu (Always on top, Show on all desktops, and see-through at 90, 75 or 50%; see-through is left out for Store apps and windows that draw their own transparency), pin to the bar or Start, close, and close all of the app's windows.

Right-click menus throughout Beckon (window buttons, pins, the Beckon button, the start menu) are drawn by Beckon in its own style, following your theme, density and text size. Use the mouse or the keyboard: Up/Down to move, Right or Enter to open a submenu or pick, Left or Esc to go back, and a letter to jump to the next item that starts with it. Tray icon menus belong to their apps and keep their own look.

**Previews:** rest the pointer on a task button and a live preview of the window appears above it. Move along the bar and the preview follows; head for the preview and it stays, even across other buttons. Click the preview to switch to the window, middle-click it (or its ✕) to close it, or right-click it for the window's menu. When you close one of several windows, the next one moves under the pointer. Turn previews off with `previews = false` under `[bar]`.

**App buttons:** apps that put buttons under their taskbar preview (play/pause and skip in music players, mute in call apps) get them under Beckon's preview too. Hover one to see its name in the title; click to use it.

**Peek:** rest on a preview for about a second and Windows shows that window alone, turning the others into glass outlines, like the Windows taskbar does. Move to another preview to peek at it right away; move off the previews to end it. Turn it off with "Peek at windows" on the Bar page (`peek = false` under `[bar]`).

**Audio on previews:** when a window's app is playing sound (or is muted), its preview gets a row with a mute button, a volume slider with a live level meter, and the volume in percent; scroll over the row to change it. The window that is playing gets a speaker next to its title. When its title matches the song Windows reports as playing, the row has play/pause and next instead of the percent. The controls act on the whole app: browsers play every tab and window through one audio process, so Windows can't tell their windows apart. Turn it off with "Audio controls on previews" on the Bar page (`preview_audio = false` under `[bar]`).

**Window snapshots:** Windows can't draw live previews of minimized windows or windows on another virtual desktop, so Beckon keeps a small picture of each window (taken a second after it gets the focus, when it loses it, every few seconds while it has it, and for other visible windows one at a time every couple of seconds when their picture is missing or over a minute old; never during full-screen games). A window that was already minimized when Beckon started shows Windows' own last frame of it when Windows has one, and its icon otherwise. Previews and Alt+Tab show that picture, marked "Minimized" or "Other desktop", and also draw it under live previews so apps that leave their live preview blank still show something. Pictures stay in memory only (at most 48, each at most 480×320) and are never written to disk. Turn this off with "Keep window snapshots for previews" on the Bar page, or `snapshots = false` under `[bar]`.

**Virtual desktops:** with two or more desktops, the bar shows a small button with the current desktop's number after your pins. Click it for a list of desktops (and New desktop), or scroll over it to step through them. The cursor menu has a Desktops row too. Each bar lists only the current desktop's windows; set `all_desktops = true` to list them all. Moving another app's window to a different desktop relies on Explorer internals that Microsoft changes between Windows versions; Beckon supports Windows 11 24H2 and later and tells you if your build isn't supported.

## Startup and memory

Beckon logs how long each startup step takes and, a minute after start and
then every 30 minutes, how much memory it uses (working set, private bytes,
GDI/USER objects and window snapshots). Settings > About and help > Startup and memory shows
the startup time and current memory, and **Copy report** puts the full report
on the clipboard.

## Install

Run the downloaded `beckon.exe` and say yes. If you built Beckon yourself, install that for your account with:

```powershell
cargo build --release
.\target\release\beckon.exe --install
```

Installing needs no administrator rights and:

- copies Beckon to `%LOCALAPPDATA%\Programs\Beckon` and starts it from there,
- starts Beckon when you sign in (switch this off in Settings > Sign-in and shell),
- adds Beckon to Apps & features, where Uninstall removes it, and to the Windows Start menu,
- with Developer Mode on, registers notification access for the installed copy, so the bell shows your notifications.

Beckon is a Windows app, so neither it nor anything it starts opens a console window. To update, install the new version the same way: Beckon closes, the files are replaced, and it starts again with your settings, pins and zones.

`beckon --uninstall` (or Uninstall in Apps & features) quits Beckon, brings the Windows taskbar back, removes autostart, the Start menu shortcut and the notification package, and asks whether to keep your settings. `beckon --uninstall --quiet` asks nothing and keeps them.

### Update from source in one step

From a clone of this repository, double-click `update.cmd` (or run it in a terminal). It fetches the latest `main`, builds it, backs up your settings to `%LOCALAPPDATA%\Beckon\backups`, installs with `beckon --update` (`--install` the first time), and then checks that the new build is installed, that Beckon is running again and, if Beckon is your shell, that it is still the shell with Explorer closed. A failed build leaves the installed Beckon as it is.

- `update.cmd -Ref <branch>` installs another branch instead of `main`.
- `update.cmd -SkipPull` builds and installs what is checked out now.
- `update.cmd -Force` doesn't stop to ask when Windows has a restart pending.

The clone needs no uncommitted changes, and is left on a detached checkout of the version it installed. If the window was opened from inside Beckon's app package (Beckon re-registers that package when it updates, which closes everything in it), the script continues in a new window outside the package.

To try a build without installing it, run `.\target\release\beckon.exe` directly. A build inside the source folder never asks to install and never changes autostart.

Command line:

| Command | What it does |
| --- | --- |
| `beckon` | Start Beckon (hides the Windows taskbar) |
| `beckon --restore` | Bring the Windows taskbar back and pause Beckon |
| `beckon --quit` | Quit a running Beckon cleanly (the taskbar comes back) |
| `beckon --install` | Install or update Beckon for your account and start it |
| `beckon --update` | Same as `--install` without the confirmation box (used by Update) |
| `beckon --version` | Print the version |
| `beckon --uninstall` | Remove Beckon and bring the Windows taskbar back |
| `beckon --uninstall --quiet` | The same without questions; your settings stay |
| `beckon --shell-now` | Close Explorer and run Beckon as your shell until you sign out |
| `beckon --explorer` | Bring Explorer back as your shell |
| `beckon --shell-on` | Start Beckon instead of Explorer every time you sign in |
| `beckon --shell-off` | Go back to Explorer at sign-in |

## Beckon as your shell

Beckon can replace Explorer entirely, which saves Explorer's memory and CPU. Settings > Sign-in and shell > **Try now** closes Explorer and runs Beckon as the shell until you sign out. The desktop is plain black unless you turn on its wallpaper or icons (below); tray icons, app bars, Settings and Store apps keep working.

- **Every sign-in:** Settings > Sign-in and shell > **Sign in to Beckon** (or `beckon --shell-on`) makes Windows start the installed Beckon instead of Explorer for your account only. Turn it off the same way or with `beckon --shell-off`. If Beckon fails to get ready on two sign-ins in a row, Explorer starts instead. `restore-explorer-shell.cmd` in your user folder undoes it from Task Manager (Ctrl+Shift+Esc, Run new task).
- **Bring Explorer back:** Ctrl+Win+Alt+E, Settings > Sign-in and shell, `beckon --explorer`, quitting Beckon, or signing out. Pause also brings Explorer back. Explorer then stays your shell until you sign out, also with **Sign in to Beckon** on; **Try now** makes Beckon the shell again sooner.
- **Startup apps:** when Windows starts Beckon as the shell at sign-in, Beckon starts your startup apps the way Explorer does: the Run and RunOnce keys, both Startup folders and Store apps' startup tasks, skipping the ones turned off in Task Manager or Settings. Like Windows, it doesn't start a Store app you have never opened, even if the app came with its startup switched on; Settings > Sign-in and shell > Startup apps and their windows says so. Settings > Sign-in and shell > Startup apps and their windows has a switch for each one: off there always wins, even if the app adds itself again or Windows loses its own switch (`off` under `[startup]` in `config.toml`). It also sets Windows' switch, except for apps installed for all users. Turning on **Sign in to Beckon** lists what will start. Apps started by something else, such as a scheduled task, are not Beckon's to stop; the log and the problem report name them and what started them.
- **Startup app windows:** Settings > Sign-in and shell > Startup apps and their windows shows which apps opened a window in the 5 minutes after your last sign-in, and lets you pick what happens to each app's first window: **Normal**, **Minimized** or **Close to tray** (for apps that keep running when you close their window). Unless you choose otherwise, Discord and Borderless Gaming are minimized (closing Discord's window can quit it) and Wave Link is closed to the tray. It works for apps started by scheduled tasks too, leaves apps you open yourself alone, and is saved in `config.toml` under `[startup.apps]`, e.g. `"steam.exe" = "minimized"`.
- **Keys Explorer used to answer** work as before: Win+R (Run), Win+E (your file manager, at your user folder), Win+I (Settings), Win+D (show desktop, again to bring windows back), Win+M / Win+Shift+M (Beckon's in both modes, since Explorer's undo needs its taskbar), Win+P, Win+K, Win+X (Beckon's menu), Win+Shift+S (snip), Win+PrtScn (screenshot to Pictures\\Screenshots), and the volume and media keys.
- **Win+arrows:** Win+Left/Right move the window to the next zone that way (your zone layout, or screen halves), onto the next monitor past the edge. Win+Up/Down do the same between zones above each other; with no zone there, Win+Up maximizes, and Win+Down restores or minimizes. `Win`+`Ctrl`+`Alt`+arrows stretch the window over the next zone too, and the opposite arrow takes it back. Win+Shift+Left/Right move the window to the previous or next monitor, and Win+Shift+Up stretches it to the full height of its screen.
- **Notifications:** if Windows doesn't draw its own pop-up for a new notification, Beckon shows it in a small card above the bar (not during Do not disturb or full-screen apps). It stays while the pointer is on it; click it for the app it is from, or its X to close it. The next one waits until the pointer is off the card.
- **USB drives:** search for *Safely remove hardware*.
- **Desktop wallpaper:** off by default. Settings > Sign-in and shell > **Desktop wallpaper** (`wallpaper = true` under `[desktop]` in `config.toml`) shows your Windows wallpaper on every monitor, with the fit and background colour from Windows' Settings. With two or more monitors, **Choose…** below the switch gives a monitor its own picture (Windows' Settings can only do that while Explorer runs). A second Beckon process draws it, which exists only while this is on: off, there is no extra process and no picture in memory. A slideshow or Windows Spotlight shows its current picture but doesn't move on by itself.
- **Desktop icons:** off by default, the switch below it (`icons = true`). They are Windows' own desktop icons in that same second process, so double-click, rename, drag and drop and the file menus are the usual ones. Right-click empty space for Beckon's menu, Shift+right-click for Windows' desktop menu (View, Sort by, New). Which system icons show (This PC, Recycle Bin...) follows Windows' desktop icon settings. Beckon remembers their places itself (`desktop-icons.toml`) and leaves Explorer's alone.
- **If Beckon crashes** it restarts as the shell, up to twice in 5 minutes; a third crash brings Explorer back on its own, with Beckon as your taskbar again.
- **Last resort:** Ctrl+Shift+Esc, Run new task, `explorer`.

## The start menu

Click the Beckon button on the bar to open the start menu above it.

- **Side by side:** your pins are on the left and All apps on the right, where the screen has room for it. Off in Settings > Start and search (`side_by_side = false`), All apps is below the pins.
- **Recent**, under the pins, has the apps, files and Settings pages you used last. Right-click one to pin it or to take it off the list. It comes from what [Search](#search) learns, so it is empty with "Learn from what you open" off; `recent = false` hides just the list.
- **Pinned** shortcuts sit at the top: apps, files, folders, shortcuts and websites. Click one to open it. Drag a pin to reorder, or right-click it for Rename, Move left/right, Unpin and Open file location.
- **Pin things** by right-clicking an app in All apps or in search results (Pin to Start), by right-clicking a window on the bar (Pin to Start), or by dropping files on the bar or on the open menu.
- **All apps** lists everything installed, A to Z. Click a letter to jump to another one. The wheel scrolls, and so does dragging the bar at the right.
- **Search:** just type. It finds pins, open windows, apps, files, open browser tabs, Settings pages and a few commands. Arrow keys pick a result and Enter opens it. See [Search](#search).
- **Footer:** your account picture and name (opens account settings), then small icons for Lock, Sleep, Sign out, Restart, Shut down, Beckon settings and Quit Beckon. Hover one for its name. See [Confirming risky actions](#confirming-risky-actions).

- **Now playing** shows above the footer while something plays or is paused: a row for each app (up to three, playing ones first) with cover, title and artist (click to bring the app forward), plus its own previous, play/pause and next. Turn it off with `show_media = false` under `[start]`.

Pins are saved in `%APPDATA%\Beckon\pins.toml`, which you can also edit by hand (right-click the Beckon button or an empty part of the bar, then Edit pins).

The Windows key opens Beckon's start menu. See [Windows shortcuts](#windows-shortcuts) to give it back to Windows.

When the bar auto-hides, the Windows key brings it up on the monitor of the window you're working in, together with the start menu, and the cursor menu's gestures and hotkeys bring it up on the pointer's monitor. It stays up (even over a full-screen app) while the menu is open. A maximized window doesn't count as full screen, so pushing the pointer to the edge still reveals the bar over it.

The Windows key also closes things: with any Beckon panel open (start menu, cursor menu, quick settings, mixer, notifications, folder lists, tray, right-click menus), pressing it closes them all and lets the bar slide away again instead of opening the start menu. Win+A, Win+N and Win+B close their own panel when it is already open.

### Windows shortcuts

Beckon answers these Windows key shortcuts instead of Windows, so they open Beckon's versions. Each has its own switch under Settings > Keyboard > Windows shortcuts, or in `config.toml`:

| Shortcut | Opens | `[windows_shortcuts]` key |
|---|---|---|
| Win (alone) | Beckon's start menu | `start` |
| Win+N | Beckon's notifications | `notifications` |
| Win+A | Beckon's quick settings, at the pointer | `quick_settings` |
| Win+S, Win+Q | The start menu, ready to search | `search` |
| Win+1 to Win+9 | The matching bar item, counting pins and windows from the left | `numbers` |
| Win+B | The tray icons | `tray` |
| Win+T | Steps through the window buttons (press T again for the next); release Win to switch | `tasks` |
| Win+Alt+D | The calendar and notifications panel | `calendar` |
| Win+V | Beckon's clipboard history (off by default) | `clipboard` |

**Where Win opens Start.** `start_position` (Settings > Start and search, "Where Start opens") picks where the start menu and the bar come up: `"pointer_monitor"` (the default) on the monitor the pointer is on, even if nothing there has focus, `"focused"` on the monitor of the window you're working in, or `"pointer"` right at the pointer.

All but Win+V are on by default; set one to `false` to give it back to Windows. Shortcuts with Shift or Ctrl (Win+Shift+S, Win+Ctrl+D) and Win+L, Win+D, Win+E, Win+X and Win+Tab always stay with Windows.

### Alt+Tab

Beckon answers Alt+Tab with its own switcher: live previews of every window,
grouped by monitor, centered on the monitor you're working on. A quick tap
switches straight to the previous window. While Alt is held: `Tab` /
`Shift`+`Tab` step in recently-used order, the arrow keys move around the grid,
`Delete` closes the selected window, `D` flips between this desktop and all
desktops, `Esc` cancels, and releasing Alt (or `Enter`) switches. Click a
preview to switch, middle-click it or its X to close it, and turn the wheel to
step like `Tab`. It has the bar's light or dark look. Full-screen games keep
Windows' Alt+Tab while game mode is on. Turn it off on the Keyboard page
(`[windows_shortcuts] alt_tab = false`); `alt_tab_all_desktops = true` lists
every desktop's windows from the start.

### Editing text

Every Beckon text box (the start menu and cursor menu search, renaming a pin, and the fields in Settings) edits like a normal Windows box:

- Ctrl+A selects all. Ctrl+C, Ctrl+X and Ctrl+V copy, cut and paste (also Ctrl+Insert, Shift+Delete and Shift+Insert). Pasted line breaks become spaces.
- Ctrl+Z undoes, a word at a time; Ctrl+Y or Ctrl+Shift+Z redoes.
- Left, Right, Home and End move the caret; add Ctrl to jump by word and Shift to select.
- Backspace and Delete remove a character, or a word with Ctrl.
- Click to place the caret, drag to select, double-click to select a word.

In the cursor menu, while the search box is empty, Left and Right still move between tiles and adjust sliders, Home and End go to the first and last row, and Delete still closes the selected window.

The start menu always opens centered on its monitor, just above (or below) the bar.

**Folders of pins.** Drag a pin to move it. Drag it onto the middle of another pin to put both in a new folder, or onto a folder to add it. Click a folder to open it over the menu; drag a shortcut out of the open folder (or right-click, Take out of the folder) to move it back to the grid. Right-click a folder to rename, ungroup or unpin it. Its icon shows up to four of its shortcuts.

## Search

The start menu and the cursor menu search the same things:

- **Apps, pins and open windows**, as you type. Apps come from Windows' own list and from the shortcuts in the Start Menu folders, so a freshly installed app shows up even when Windows hasn't listed it yet. Apps whose program is gone are left out. The list is read again each time you open search.
- **Sums and conversions:** type "12*(3+4)", "sqrt 2", "2^10", "5!", "15% of 80" or "5 km to mi", "70 f in c", "2 gb to mb", "3 cups to ml". The answer shows first; Enter copies it. Units cover length, weight, volume, area, time, speed, data and temperature. Trig works in degrees. There's no currency (it would need live rates).
- **Settings and Control Panel:** "wifi", "screen saver", "refresh rate", "environment variables", "device manager", "uninstall" and so on open the matching Windows Settings page, Control Panel task or system tool. Beckon knows every Settings page by its common names, the classic tools (Device Manager, Services, Event Viewer, Registry Editor, Power Options, Network Connections and more), and reads Windows' own list of Control Panel tasks (in your Windows language) in the background. Pages and tools your PC doesn't have are left out. While Beckon runs as the shell, Folder Options and a few other pages that need Explorer open the matching Settings page, or are left out if there is none. Each result says whether it's Settings, Control Panel or a tool.
- **Browser tabs** open in Edge, Chrome, Brave, Vivaldi, Opera and Firefox. Picking one brings its window forward and switches to that tab.
- **Files and folders** in your profile. Beckon asks the Windows Search index and also keeps a small index of its own (Desktop, Documents, Downloads, Pictures, Music, Videos and OneDrive, refreshed every 15 minutes), so files show up even when Windows Search is off. Right-click a file in the start menu to pin it or open its location.

Files and tabs arrive a moment after the rest, so typing never waits on them; those that still fit what you type stay until then. Accents don't matter: "cafe" finds "Café".

**What comes first:** an open window comes before the pin or app entry that would start it, the ones you used last first. The window you were just in comes after its app's other windows. An app is found by any word of its name as well as by the first: "wave link" lists Elgato Wave Link before a folder called Wave Link Icons. In the cursor menu, the best few results of any kind are together under *Best matches*, with the usual groups below.

**Search learns:** apps, files and Settings pages you use often come higher in the results, and what you used in the last day or so higher still, but a clearly better match still comes first. A window counts as used after a few seconds in front, however you got there, and an app's pin, entry and windows count as one. Beckon keeps which apps, files and pages those were, how often and when last, never what you typed or what a window's title says, in `%LOCALAPPDATA%\Beckon\opened.toml` on your PC. Files you opened in other apps move up too: Beckon reads Windows' own list of recent files for that and keeps no copy. Things you stop using fade over the months. Turn it off with "Learn from what you open" on the Start menu page (`learn = false`), or press **Forget** there to start again.

**Keys in the start menu:** the arrow keys and `Tab` go through your pins and all apps, `Enter` opens, `PageUp`, `PageDown`, `Home` and `End` jump. In the results, `↑` `↓` go around the ends and `PageUp` `PageDown` move by a page.

**Type on the desktop:** with the desktop in front (no window focused), just start typing. The start menu opens with what you typed in its search box. Ctrl, Alt and Win shortcuts and renaming a desktop icon work as before. Turn it off on the Start menu page in Settings.

```toml
[search]
files = true
tabs = true
settings = true
type_on_desktop = true
learn = true                # what you use often or used lately comes first
```

## Performance widget

Turn on **Performance widget** on the Bar page (`[bar] perf_widget = true`, off
by default) to show CPU, graphics and memory use on the bar, updated every two
seconds. Graphics is the busiest GPU engine, the way Task Manager counts it.
Hover for details (memory in GB), click to open Task Manager. Turn on
**Network speed in the widget** (`[bar] perf_network = true`, off by default)
to add download and upload speed, summed over your physical network adapters.

## Batteries

Connected Bluetooth devices that report a battery level (headphones, mice,
keyboards, controllers) show it on the bar next to the volume icon, as a small
symbol and a percentage. A laptop's own battery shows there too, with a charging
symbol while it charges. At 20% or less they turn red. Hover to see the name,
click to open the matching Windows settings page. The bar has room for the three
emptiest devices; the others are in the last one's hover text. Without a battery
nothing shows. Turn it off on the Bar page (`[bar] batteries = false`).

The cursor menu and quick settings have a row for each battery. For a laptop it
also says that it is charging, or how much time is left.

Levels come from Windows, and Bluetooth Low Energy devices are also asked
themselves. Beckon reads them when a device connects or disconnects, when the
menu or mixer opens, and every five minutes. Devices with their own USB receiver
usually don't tell Windows their level and don't show. To stop reading Bluetooth
levels, turn off **Bluetooth battery levels** (`[mixer] bluetooth_battery = false`).

## Wi-Fi signal

While Wi-Fi is on, a symbol next to the volume icon shows how strong the signal
is, with one to four parts lit, and none while it isn't connected. Hover for the
network's name and the strength in Windows' own steps, 0 to 5; click to open the
Wi-Fi page of Windows' settings. The Wi-Fi button in quick settings shows the
strength too. Beckon reads it when the network changes and every 15 seconds
while connected, and needs no location permission for it. Turn the symbol off on
the Bar page (`[bar] wifi_signal = false`).

## Microphone and camera in use

While an app uses the microphone or camera, a microphone or camera icon with
an orange dot shows beside the tray (two dots when both are in use). Hover to
see which apps; click to mute or unmute the microphone, or, when only the
camera is in use, to open the camera privacy settings. Beckon reads Windows'
own record of what is in use every two seconds. Turn it off on the Bar page
(`[bar] privacy_dot = false`).

## One button per app

Windows of the same app share one button on the bar (matched by the app's
AppUserModelID, or its program when it has none). The running mark under the
button shows how many: a short line for one window, a dot per window for two to
four, and four dots and a dash for more (symbols, not a number, so it can't be
mistaken for unread messages). A pinned app's windows show on its pin instead of
a second button: the pin gets the running mark. Hover for previews of all
its windows (click one to switch, X or middle-click to close it). Click switches
to the app's last-used window, and clicking again steps through the others;
with a single window, clicking it while it's in front minimizes it.
Middle-click opens a new window. Right-click lists the windows, plus Close all
windows. Dragging a button moves all its windows together. Drop a button (or a running pin) on another monitor's bar to move its windows to that monitor, keeping their relative size and place. Turn it off with
**Group windows of the same app** on the Bar page (`[bar] group_windows`).

The pins at the bottom of the cursor menu work the same way: a running app shows
its dots and badge, a click switches to it (stepping through its windows),
middle-click opens a new window, hovering shows previews, and right-click lists
its windows.

## Do not disturb schedule

On the Notifications page in Settings, **On a schedule** turns Windows' Do
not disturb on at a set time and off again later (for example 22:00 to 07:00,
every day, weekdays or weekends; a span past midnight counts for the day it
starts). **During full-screen apps and games** does the same while a
full-screen app has the focus. Beckon only switches when a span starts or
ends, so changing Do not disturb by hand in between sticks, and it only turns
off what it turned on. Both are off until you set them (`[dnd]` in config.toml).

## Unread badges and attention

Apps mark their taskbar button with a small badge: Discord shows a red dot for
unread messages and a red number for pings. While Beckon replaces the taskbar it
receives these badges itself (Windows normally sends them to the hidden taskbar)
and draws them in the top-right corner of the app's icon, on the bar and in the
cursor menu. When Beckon quits or the Windows taskbar is shown again, Windows'
taskbar gets its badges back. After a short break (an update, a crash, a pause)
Beckon shows the badges it had again: it keeps the small pictures in
`%LOCALAPPDATA%\Beckon\badges.toml`, because many apps, Discord too, only send a
badge when it changes. One set before Beckon first started shows once the app
sends it again.
Windows that flash for attention get an orange tint until you switch to them. Progress that apps report (downloads, file copies, installers) shows on their button: a green bar and tint, yellow when paused, red on error, and a moving stripe when the length is unknown (**Show progress on buttons**, `[bar] app_progress`).
Turn these off with **Show unread badges from apps** and **Highlight windows
asking for attention** on the Bar page (`[bar] app_badges`, `[bar] attention`).

## Pins on the bar

You can pin shortcuts, folders and groups to the bar. They sit right after the Beckon button.

- **A folder** shows as one icon. Click it to open a list of its shortcuts and files right above the bar; subfolders open as a second list beside it. Click the list's title to open the folder in File Explorer. The list is read fresh each time it opens, so it always matches the folder.
- **A group** is a list you fill yourself. Drop files or shortcuts on its icon to add them, or drag one pin (or a window button) onto the middle of another pin to make a new group of the two.
- **Pin one** by right-clicking the Beckon button (Pin a folder to the bar, New group on the bar), from the start menu (right-click, Pin to the bar), or under Pins on the Bar page of Beckon Settings, where you can also rename, reorder and remove them.
- Right-click a pin on the bar for Open folder, Edit, Move left/right and Unpin.
- Set "Open folder lists on hover" on the Bar page if you'd rather not click.

Bar pins are saved with the start menu pins in `pins.toml`.

## Quick notes

Type "notes" in the cursor menu (or pick **Quick notes** among its commands)
for a small note at the pointer. Write as much as you like, on as many lines
as you like; it is saved to `%APPDATA%\Beckon\notes.txt` as you type. Esc or
clicking elsewhere closes it, and the text is there next time. Give it a
hotkey on the Keyboard page (`[hotkeys] notes`, none by default).

## The cursor menu

The menu opens at the pointer: below it, above it, or beside it when it is too tall for either. It closes when you click elsewhere or press `Esc`; double right-click elsewhere and it opens there instead. The window you used before the current one is selected, so `Enter` switches back to it, like a tap of Alt+Tab. Start typing to search open windows, installed apps (desktop and Store apps) and commands together, with the best matches on top; the search box stays where it is while the results change. Typing in quick settings or the layout menu searches the same things; empty the box to get their controls back.

| Key | Action |
| --- | --- |
| Type | Search |
| `↑` `↓` or `Tab` / `Shift`+`Tab` | Move the selection |
| `PageUp` `PageDown` | Move by a page |
| `Home` `End` | First and last row, while the search box is empty |
| `Enter` | Switch to the window, launch the app, or run the command |
| `Delete` | Close the selected window (its ✕ and middle-click work too) |
| `←` `→` | Adjust a slider (`Ctrl` for bigger steps), or move between tiles |
| `Space` | Press the selected tile |
| `Esc` | Close the menu |

Right-click a window for the same menu as on the bar.

### Quick settings (`Alt`+`Shift`+`Q`)

- **Tiles** on top, each with how it is now: Wi-Fi (network and strength), Bluetooth (how many devices are connected), Do not disturb, night light, dark mode, HDR, your profiles and, if you add it, mute. A click switches it; with HDR on several displays it asks which one. A right-click opens its page in Windows' settings. Wi-Fi and Bluetooth use Windows' radio API. Night light and Do not disturb have no public Windows API, so Beckon flips the same settings Windows does; if that ever fails, the tile opens the matching Settings page instead. Pick and order the tiles on the Menus and sizes page in Settings.
- **Volume:** the arrow beside it (or `Enter`) lists where sound can play, with the battery of Bluetooth headphones, plus mute, the mixer and Windows' sound settings. Click the speaker to mute. Under it are the apps that made sound lately.
- **Brightness:** a slider per monitor. External monitors are controlled over DDC/CI, which most monitors support (sometimes it has to be switched on in the monitor's own menu). Monitors without it are listed as unsupported.
- **Now playing:** a row for every app that reports its media to Windows (Spotify, browsers, media players), playing or paused, with its cover art and its own previous, play/pause and next. It says Playing or Paused next to the artist, and the pause button is highlighted while the app plays. Click the song to bring the app forward. AIMP, which doesn't report to Windows, gets a row too. Browsers report one item each, so two tabs in the same browser share a row. The full menu also has small buttons that press the media keys when there is no media to control.

Sliders follow the mouse wheel when the pointer is over them. Drag or click the track to set one; a click on its name or number changes nothing.

The menu has the same row of small icons at the bottom as the start menu (lock, restart, quit and so on).

### Layout (`Alt`+`Shift`+`L`)

Snaps the window that was in front when you opened the menu: halves, thirds, two thirds or maximized. The window's invisible resize borders are accounted for, so edges line up exactly.

### Commands and pins

The ☰ button at the left of the bottom row opens every command in a menu: Settings, Volume mixer, Task Manager, File Explorer, Show desktop, Lock, Beckon settings and Quit Beckon. Typing in the search box still finds them. Lock and Quit count their confirming presses on the matching bottom-row icon.

The bar's pins sit in a strip just above the bottom row, in the same order as on the bar: click to open, a folder or group opens its list, right-click to move or unpin. Up to two rows show; the mouse wheel scrolls through more. Pins are shared with the bar, so pinning or unpinning in either place shows in both. (The old `[menu] pinned` list in config.toml is no longer used.)

```toml
[menu]
width = 440
```

### Clipboard history (`Alt`+`Shift`+`C`)

Lists your last 50 copies (text and images) with a search box; click one, or
press `Enter`, to paste it into the window you were in. Pinned **snippets**
come first and are kept in `snippets.toml`; the history itself lives in memory
only and is gone when Beckon quits. Copies that apps mark as private (password
managers) are skipped. Right-click an entry to paste, copy, pin it as a
snippet, delete it or clear the history. Turn history off on the Keyboard page;
`Win`+`V` can open it instead of Windows' clipboard (off by default).

## Tray and notifications

Tray icons live in the bar on your main monitor (set `tray_on_all_monitors = true` under `[bar]` for every monitor). Icons you promoted in Windows Settings (Personalization > Taskbar > Other system tray icons) and programs listed in `pinned` show on the bar; the rest are behind the `^` button. Click, double-click, right-click and hover work as they do on the Windows taskbar.

The bell and the clock open Beckon's own notification panel: notifications grouped by app, newest first, with dismiss, clear app and clear all. Longer ones show up to three lines. A dot on the bell means there are notifications.

Windows only lets apps it has registered read notifications. The installed Beckon registers itself when Windows' Developer Mode is on. If something is missing, the panel says what, with a button for it: install Beckon, open the Developer Mode setting, or restart Beckon. After that, click the bell and choose Allow. Known limitation: Windows 11 doesn't open its own notification center or calendar while its taskbar is hidden, so with Beckon replacing the taskbar, Beckon's panel is the way to see notifications.

Without Developer Mode, or for a copy you built yourself, `packaging\register.ps1` registers `beckon.exe` with a certificate of its own (it asks for admin rights, and deletes the certificate's key once the package is signed; with `-DevMode` it uses Developer Mode and no certificate). `packaging\unregister.ps1` removes the package, and the certificate if you want. Run `register.ps1` again if you move `beckon.exe`.

```toml
[tray]
enabled = true                  # false keeps tray icons on the (hidden) Windows taskbar
pinned = ["discord.exe"]        # always on the bar, by program file name
show_all = false                # true puts every icon on the bar
```

How it works: Beckon registers its own tray window, which apps find first, and passes a copy of every message on to Explorer. Explorer's tray stays complete, so if Beckon quits or crashes nothing is lost.

### Calendar and weather

Clicking the clock (or the bell) opens the notifications with a month calendar
below them: arrows or the wheel switch months, the dot marks days with events, and clicking
a day lists its events from Windows' calendar (Windows asks once for access).
Type a city under
Settings > Notifications and clock > **Weather city** to see the current weather and the
next five days from [Open-Meteo](https://open-meteo.com) (no account needed;
"Portland, US" picks the right Portland). `[clock]` in `config.toml`:
`calendar`, `events`, `weather_city`, `fahrenheit`.

## Volume mixer

A detailed mixer in Beckon's style: every output device and every app playing sound on it, each with its own volume slider, mute button and live level meter.

- **Open it** with the volume icon on the bar (next to the tray), the arrow beside Volume in quick settings, "Volume mixer" in the cursor menu, or `Alt`+`Shift`+`V`.
- **The volume icon** shows the current level. Scroll over it to change the volume, middle-click it to mute.
- **In the mixer:** drag or scroll a slider, click the speaker to mute. Click a device's name to make it the default output. Right-click an app for **Play on**, which sends just that app to another device (or back to the default). Right-click anything for Sound settings.
- **Keys:** Up/Down pick a row, Left/Right change its volume (`Ctrl` for steps of 10), `M` or `Space` mutes, `Enter` makes a device the default, `Esc` closes.
- It updates live as apps start and stop sound and devices come and go.
- Settings > Bar: turn the volume icon off, or Settings > Sound: show only the default device in the mixer (`[mixer] all_devices = false`).

Making a device the default and Play on use the same undocumented Windows features other mixers rely on. If Windows ever refuses them, the mixer hides those actions.

Every app that can play sound is listed, also when it is quiet right now;
apps that are playing come first and carry a small dot. An app that made no
sound for 30 seconds is marked "Inactive", also when it keeps a silent sound
stream open.

Quick per-app volume:
- Quick settings (the cursor menu and Win+A) has a
  slider for up to 5 apps that made sound in the last 30 seconds, playing ones
  first; the mixer has all of them. A slider stays while the menu is open. Click an app's icon to mute it.
- Alt+wheel over a window button on the bar changes that app's volume, and
  Alt+middle-click mutes it. A muted app's buttons show a small crossed
  speaker.
- Settings > Sound > "App volumes in quick settings" turns these sliders off.

**On the bar.** Scroll over the volume icon to change the volume. Click the icon for the mixer, middle-click to mute. Right-click it for Mute, Mute microphone, Output device and Input device (pick the default), Volume mixer, the legacy Windows volume mixer, Sound settings and the classic playback and recording control panels.

### App sound rules

Right-click an app in the mixer and pick **Always do this** to make it start
muted, at its current volume, or on the device it plays on now, every time it
opens its sound. Rules apply once per new process of the app (apps already
running when Beckon starts are left alone). See and remove rules on the
**Sound** page in Settings; they live in `app_rules.toml`:

```toml
[[rules]]
app = "c:\\program files\\spotify\\spotify.exe"   # or just "spotify.exe"
name = "Spotify"
volume = 30
device = "{0.0.0.00000000}.{…}"            # an output device id
device_name = "Headphones"
```

**Bluetooth battery:** the mixer shows the battery level of connected Bluetooth
headphones on their row ("Battery 80%"). See [Batteries](#batteries).

## Volume pop-up

Beckon replaces Windows' volume pop-up. The volume keys (and headset buttons
that send them) change the volume in 2% steps, and a small pill shows above the
bar on the monitor you're using: the output device, a speaker button (click to
mute), a slider you can drag or scroll, and the level. It also shows when the
volume changes somewhere else (another app, a device's own buttons), but not for
changes made in Beckon itself, and never over a full-screen game (the volume
still changes). It fades about 1.5 s after the last change, or once the pointer
leaves it. Turn it off with **Beckon volume pop-up** on the Sound page
(`[windows_shortcuts] volume_osd`); the keys then go back to Windows.

## Profiles

A profile (say "Gaming" or "Work") keeps the bar's settings, game mode, the
master volume, the default output and input devices, and the app sound rules,
and switches all of them at once. Right-click the Beckon button > **Profiles**
> **Save current as new profile**, then rename it and give it a hotkey on the
**Profiles** page in Settings (**Update** saves the current setup into it
again). Switch from that same submenu, from the profile tiles in quick
settings (`"profiles"` in `quick_tiles`) or with its hotkey. Profiles are files
in `%APPDATA%\Beckon\profiles\`.

## Games and full-screen apps

While a game or another full-screen app has the focus on a monitor, Beckon
stays out of its way there: the bar doesn't slide up when the pointer touches
the edge, a docked bar steps aside, and the menu's double-click goes to the
game instead of opening the cursor menu. Beckon counts a window as full screen
when Windows reports exclusive Direct3D full screen or presentation mode, or
when the focused window covers the whole monitor without being maximized
(borderless games).

A bar that is always up (docked, or with auto-hide off) stays away for as long
as its monitor shows a full-screen app, also while you work on another
monitor. It comes back when you leave full screen or bring another window to
the front there; small windows kept on top don't count. A window that was
maximized before it went full screen counts here too. A bar that auto-hides
still comes up at the screen edge while the focus is on another monitor.

Games in a window keep their double-clicks too: the menu's double-click is left
to any window that belongs to a game, full screen or not. A game is an app
Windows' Game Bar has recognized (its list in `HKCU\System\GameConfigStore`)
or one installed in a game store's library (Steam, Epic, GOG, Xbox, Riot,
Ubisoft, EA, Amazon). "The menu's double-click works in games" turns this off.

The Windows key and Beckon's keyboard shortcuts still work over a game, and
the bar hides again when you close what they opened. The Games page in
Settings has "Stay hidden in full-screen apps and games" (on) and "The menu's
double-click works in games" (off).

Other programs on the PC can ask Beckon whether a window is a game:
[Oopskey](https://github.com/CyberOwl7/Oopskey) does, to stop checking the
typing there. They send the registered window message `Beckon.IsGame` to the
window of class `Beckon.Main`, with the window in question as WPARAM. The answer
is 2 for a game (as above, or anything in exclusive Direct3D full screen), 1
for anything else and 0 from a Beckon that is too old to know.

### Quiet background apps while gaming

Apps you list (Settings > Games > "Quiet background apps while gaming",
or right-click an app's button on the bar > "Quiet while gaming") run in
Windows' efficiency mode while a game or other full-screen app has the focus:
EcoQoS (the CPU runs them slowly and efficiently), Below normal priority
("Strong": Idle, exactly like Task Manager's leaf) and low memory priority.
New processes of those apps are caught every two seconds. The app in focus is
never quieted, and one you switch to gets its settings back right away.
Everything goes back 15 seconds after the game leaves full screen, when Beckon
is paused, and when it closes; what each process had is kept in
`%LOCALAPPDATA%\Beckon\quiet.toml` meanwhile, so a crash restart puts it back
too. Beckon runs without admin rights, so apps running as admin are skipped
(Settings says which), and Windows' own programs can't be added. In
config.toml: `quiet_while_gaming`, `quiet_apps` and `quiet_strong` under
`[general]`. Profiles keep whether it's on.

## Zones

Each monitor has a zone layout. Wide screens (2:1 or wider) start with a wide center column between two side columns; other screens start with two columns.

- **Drag into a zone:** while dragging a window by its title bar, click the right mouse button. The zones appear; release the left button over one to snap the window into it. Click right again to hide the zones and drop normally. Settings > Zones can also show them while `Shift` is held, or on every drag (a right-click then hides them).
- **Two zones at once:** rest on the line between two zones for a moment and let go to cover both; where more zones meet, all of them.
- **Span zones:** hold `Ctrl` while dragging over zones to cover every zone between the first and the current one.
- **Out of a zone:** a window dragged out of its zone gets back the size it had before, as soon as you drag it. If you first hold it still for a moment, it changes when you let go.
- **Changing zones:** windows in zones move along when you change the layout or the gap.
- **Resize neighbors together:** dragging the edge between two windows in zones resizes both, and every other window along that edge. The layout itself stays as it is. Settings > Zones turns this off.
- **Windows that don't fit:** one with a fixed size goes to the middle of the zone; one that needs more room than the zone has stays on the screen.
- **From the menu:** `Alt`+`Shift`+`L` lists the zones of the window's monitor under "Zones".
- **Edit zones:** `Alt`+`Shift`+`Z` (or "Edit zones" in the Layout menu) opens the editor on the monitor under the pointer. Click a zone to split it, `Shift`+click to split it across, drag a line to resize, right-click a line to merge the zones on both sides. The card at the top has a picture of each ready-made layout (two, three or four columns, wide center, grid, priority grid, two rows) and buttons for Undo, Clear, Cancel and Save. The keys do the same: `1`–`7`, `Ctrl`+`Z`, `Backspace`, `Esc` and `Enter`. Lines snap to halves, thirds and quarters of the screen, to other lines and to the middle of the zone they split; hold `Alt` to put them anywhere. If you click away before saving, the editor brings your changes back the next time you open it on that monitor.
- **Choose a layout:** Settings > Zones steps through the presets and the monitor's own custom layout. Layouts belong to the monitor itself, so they stay with it when monitors are added or change places.

Layouts are saved in `%APPDATA%\Beckon\zones.toml`, which you can also edit by hand. The gap between zones is set in config.toml:

```toml
[zones]
gap = 8   # pixels between zones and around the edge
resize_together = true
```

## Triggers

| Default | Action |
| --- | --- |
| Double right-click | Menu at the cursor |
| Right-click the empty desktop | Menu at the cursor |
| While dragging a window with the left button, click right | Show zones (or hold `Shift`, or always: Settings > Zones) |
| `Alt` + `` ` `` | Menu at the cursor |
| `Alt` + `Shift` + `W` / `Q` / `A` / `L` | Menu: windows / quick settings / apps / layout |
| `Ctrl` + `Alt` + `Shift` + `B` | Escape hatch: bring the Windows taskbar back and pause Beckon (press again to resume) |

For the double right-click, the first click still reaches the app under the cursor, so context menus open as fast as ever. Only the second click is Beckon's: it closes the app's context menu and opens Beckon's menu instead. Settings > Cursor menu can switch the trigger to a double wheel click (the first middle click then still reaches the app, so middle-click on links and tabs keeps working) or turn it off. On Explorer's desktop, a right-click on an icon still gets Explorer's menu, and Shift+right-click on empty space opens Explorer's own desktop menu (View, Sort by, New, Personalize).

Configs from before this setting only have `wheel_double_click`: `true` (the old default) now means the double right-click, `false` keeps the mouse trigger off.

## Confirming risky actions

Lock, sign out, restart, shut down and Quit Beckon take three presses: the first press arms the icon and shows "Press twice more to restart", the second shows "once more" in red, and the third runs it. Presses closer together than 0.3 seconds count as one, so a double-click can never get there by accident. If you stop, the icon disarms after 3 seconds. The Lock and Quit Beckon commands in the cursor menu count the same way. Sleep and the settings icons run on the first press. Change the number of presses with `confirm_presses`.

Lock, sleep, sign out, restart and shut down also run only for a real person:
Beckon ignores the confirming press when it came from synthetic input (test
automation, remote-control tools), and turns all of them off while the file
`%APPDATA%\Beckon\no-power-actions` exists. Each blocked or allowed request
is written to the log.

## Settings

Just start typing (or press `Ctrl`+`F`, or click the search box at the top of the
sidebar) to find a setting on any page by its name, description or a common word for it
("autohide", "thumbnail", "dark"). Results keep their controls, so you can
change them right there; **Open page** jumps to the page with the matches
outlined. `Esc` clears the search.

Open **Beckon Settings** from the start menu (the gear at the bottom), by right-clicking the Beckon button, or by typing "Beckon settings" in the cursor menu. It has a page each for the look, the bar, Start and search, the cursor menu, sound, notifications and the clock, zones, the keyboard, games, signing in, profiles, and help. Changes apply right away. Rows with an arrow open to show more, and what you remove can be brought back with **Undo** for a few seconds. Everything works with the keyboard too: type to search, Tab and the arrows move, Space or Enter presses, left and right change a choice or a number. While it is open, its gear (Beckon's ring and dot with teeth, in your accent color) sits at the right end of the bar next to the clock, apart from your open apps.

**Menus and sizes** lets you show, hide and reorder the cursor menu's sections, the quick settings tiles, the start menu's sections and the small icons at the bottom, and set spacing (compact, normal, large), text size, bar icon size, bar button width and the size of both menus.

### Theme

The **Look** page sets the accent colour used for highlights, switches and the active-window line: **Windows** (your Windows accent), **Wallpaper** (picked from the most colourful part of your desktop picture, and updated when the wallpaper changes) or **Custom** (any hex colour, e.g. `#4CC2FF`). **Translucency** makes the bar and panels see-through: **System** follows Windows' transparency effects, **Off** is solid, **Light** and **Strong** set how much shows through. Windows only draws the blur when its transparency effects are on (Settings > Personalization > Colors); with them off, the glass falls back to a solid tint.

```toml
[theme]
accent = "windows"          # "wallpaper" or "custom"
custom_color = "#4CC2FF"
translucency = "system"     # "off", "light" or "strong"
```

While Settings is open, the bar on every monitor stays visible so you can see changes to its look as you make them. The **Show bar** switch at the bottom of the sidebar turns that off, for example to try auto-hide.

### Drag and drop on the bar

- Drag a pin or window button sideways to reorder it. Pin order is saved; window order lasts while those windows are open.
- Drag a window button into the pin area to pin its app.
- Drag a pin more than a short distance off the bar and release to unpin it (the hint says "Release to unpin").
- Drop a pin or window onto the middle of a group or folder pin to add it there.
- Files and shortcuts dropped from Explorer onto the bar become bar pins at the drop position (onto a group: added to the group; onto the Beckon button: pinned to Start).
- A drag only starts after the pointer moves a few pixels, so normal clicks still work.

To change a hotkey, click it and press the new keys (Esc cancels, Backspace turns it off). Settings warns you if another app already uses that shortcut.

Everything Settings changes is written to `%APPDATA%\Beckon\config.toml`. Your comments and anything you typed by hand stay in the file, so you can keep editing it directly too. The file is created with defaults on first run, and saved changes apply right away.

```toml
[general]
replace_taskbar = true      # false keeps the Windows taskbar
restart_after_crash = true
confirm_presses = 3         # presses for lock, sign out, restart, shut down and quit
density = "normal"          # "compact" or "large": row heights in the menus
text_scale = 100            # percent, 80 to 150
animations = "on"           # bars slide, panels fade; "windows" follows Windows' switch, "off" jumps
updates = "tell"            # newer releases: "auto" installs them, "tell" shows a dot, "off" doesn't look

[footer]                    # small icons at the bottom of the menus, in order
items = ["lock", "sleep", "sign_out", "restart", "shut_down", "settings", "quit"]
                            # also "windows_settings"

[windows_shortcuts]         # Windows key shortcuts Beckon answers; false gives one back
start = true                # Win alone
notifications = true        # Win+N
quick_settings = true       # Win+A
search = true               # Win+S, Win+Q
numbers = true              # Win+1..9
tray = true                 # Win+B
tasks = true                # Win+T
calendar = true             # Win+Alt+D

[start]
sections = ["pinned", "all_apps"]
side_by_side = true         # All apps beside the pins, at least 900 wide
recent = true               # what you used last, under the pins
show_user = true
show_media = true
width = 600
height = 700

[menu]
sections = ["windows", "desktops", "quick", "apps", "search", "commands"]   # "search": files, tabs, Settings pages
quick_tiles = ["wifi", "bluetooth", "dnd", "night_light", "dark_mode", "hdr", "profiles"]   # also "mute"

[hotkeys]                   # "" turns a hotkey off
menu = "Alt+`"
windows = "Alt+Shift+W"
quick_settings = "Alt+Shift+Q"
apps = "Alt+Shift+A"
layout = "Alt+Shift+L"
zone_editor = "Alt+Shift+Z"
escape_hatch = "Ctrl+Alt+Shift+B"

[mouse]
menu_click = "right"         # "wheel" or "off"
desktop_right_click = true
zone_trigger = "click"       # "shift", "always" or "off"

[bar]
edge = "bottom"             # or "top"
height = 32                 # 24 to 64; 40 and up shows the date under the time
mode = "centered"           # default for every monitor: "centered", "docked", "floating" or "off"
monitors = { "2" = "floating" }   # older per-monitor style overrides; [bar.layouts] wins
floating_margin = 8         # gap around a floating bar
floating_max_width = 0      # 0 spans the monitor; e.g. 1600 for a centered pill on an ultrawide
blur = true
theme = "system"            # "dark", "black" (for OLED screens) or "light"
show_date = true
task_scope = "monitor"      # each bar lists the windows on its own monitor; "all" lists every window
task_area_max_width = 1600  # task buttons stay centered and never spread wider than this
task_max_width = 200        # widest a single task button gets
task_labels = true          # false for icon-only buttons
auto_hide = true            # centered and floating bars slide away when not in use
smart_hide = false          # with auto_hide: only hide while a window overlaps the bar
hide_delay_ms = 400         # how long after the pointer leaves before the bar hides
hide_while_typing = true    # typing in another app hides a centered or floating bar at once
centered_max_width_pct = 60 # widest a centered bar grows, as a share of the monitor
auto_icon_size = true       # icons grow with the bar height (about 60% of it)
icon_size = 16              # 12 to 48, used when auto_icon_size = false
button_width = 0            # 0 sizes task buttons to the bar height
previews = true             # live window previews on hover
snapshots = true            # keep small in-memory window pictures for previews
preview_audio = true        # mute/volume/meter on previews of windows playing sound
app_badges = true           # apps' unread badges (Discord's dot / ping count)
attention = true            # orange tint on windows flashing for attention
show_desktops = true        # desktop button when there are 2+ virtual desktops
all_desktops = false        # list windows from every virtual desktop
media_player = false        # compact player (cover, song, play/pause) on the bar; "+2" opens the rest

[bar.layouts.2]             # monitor 2 (1 is the leftmost); leave out a key to follow [bar]
mode = "docked"             # "centered", "docked", "floating" or "off"
edge = "top"
pins = false                # bar pins on this monitor
tray = true                 # tray icons (default: main monitor only, or tray_on_all_monitors)
clock = true
```

**Per-monitor layouts.** On the Bar settings page, the **Per monitor** section has a **Monitor** picker. Pick a monitor to give its bar its own style, edge, and whether it shows pins, tray icons and the clock. "Same as above" and "Default" follow the main bar settings.

A centered bar (the default) is one compact pill in the middle of the bottom edge: the Beckon button, your windows as icons, a divider, then tray icons, the bell and the time. It grows and shrinks as windows open and close, up to `centered_max_width_pct` of the monitor; past that the icons shrink, then the rest go behind a "…" button. Hover a window icon for its title, and the time for the full date. The buttons reach down to the edge of the screen, so a click at the very edge counts (not with the blur on, which would show in the gap).

A docked bar reserves its strip of the screen like the Windows taskbar does, so maximized windows stop above it. A floating bar hovers above windows with a gap around it and reserves nothing. All of them hide while a full-screen app covers their monitor.

With `auto_hide`, centered and floating bars slide off the screen shortly after the pointer leaves them (`hide_delay_ms`). Touch the bottom edge of the monitor (or press a menu hotkey) to bring them back. They stay up while a menu, flyout or panel opened from them is open. The slide runs in Windows' own compositor, so it stays smooth while Beckon is busy, and icons glide to their new places when a window opens or closes. A pressed icon gives way a little, and the pin of an app that is starting pulses until its window is there (for five seconds at most). "Animations" on the Appearance page turns all of that off. With `smart_hide` the bar only hides while a window overlaps it, so it stays visible over an empty desktop.

With `hide_while_typing` (on by default, "Hide while typing" on the Bar page), typing in another app slides the centered or floating bar on that app's monitor away at once, even with the pointer resting on it, so it doesn't cover the field you type in. It comes back when you move the pointer to the screen edge, or, for a bar that doesn't auto-hide, as soon as you move the pointer. Shortcuts with Ctrl, Alt or Win don't count, and neither does typing in Beckon itself. The bar stays while a Beckon menu, panel or Settings holds it open. Windows can't reliably tell whether a text field has the cursor, so any typing key counts, single-key shortcuts included. Beckon only notes that a key was pressed, never which one. Keys typed into apps running as administrator can't be seen, so the bar stays there.

## Back up and update

**Export and import:** Settings > About and help > Back up or move your settings. Export saves `beckon-settings.zip` with your config, pins and zones. Import on another PC (or after a reinstall) replaces them and keeps the old files next to them as `*.before-import`.

**Updates:** once a day Beckon asks GitHub whether a newer release of [CyberOwl7/Beckon](https://github.com/CyberOwl7/Beckon/releases) is out. A little after its first start the installed Beckon asks, once, whether to install updates automatically; closing the question counts as no. Settings > About and help > Updates has the same choice:

- **Install automatically** (`updates = "auto"` under `[general]`): Beckon downloads the new version in the background and installs it when nobody has touched the PC for five minutes, nothing is in full screen and no Beckon window is open, or at the next sign-in. The bar is gone for a moment while Beckon restarts, and the clipboard history starts empty again.
- **Tell me** (`"tell"`, also as long as nothing was chosen): the Beckon button shows a small dot, and its right-click menu and the About page offer **Update**.
- **Off** (`"off"`): Beckon doesn't look. The older `check_updates = false` still means this.

Beckon only installs a release that is signed with the publisher's key or its spare (their public halves are in `packaging/update-key.txt`) and whose program starts and reports the right version. The version before stays next to the new one until that has run for 30 seconds. If the new one crashes, hangs or doesn't come up, the old one is put back and started again, Beckon says so, and it doesn't install that version by itself again. A copy of your settings from before each update is in `%LOCALAPPDATA%\Beckon\backups`.

## Publish a release

The scripts in `scripts/` can be double-clicked, or run from RepoDeck, which lists them as tasks:

- **Build Beckon** gets the latest pull and makes a release build. **Test Beckon** runs the unit tests.
- **Publish release** suggests the next version, then tests, builds and signs Beckon on this PC, commits the version to `main`, pushes the tag `vX.Y.Z` and publishes `beckon.exe` and its signature as a GitHub release with `gh`. It needs a clean checkout of `main`. If it stops halfway, run it again to finish. `-DryRun` only checks; `-Version 1.2.0` and `-Yes` skip the questions. It stops if [osv.dev](https://osv.dev) knows a security hole in one of the libraries; `-IgnoreProblems` goes on anyway.

The first run makes the signing key, `%USERPROFILE%\.beckon\update-signing-key.json`. Keep a copy of it somewhere safe and never share it: without it, everyone has to install the next version by hand.

There is a spare for that, `update-signing-key-spare.json` in the same folder, made by the first release that has none. Move it off the PC, to a USB stick or a password manager. If the signing key is ever lost or stolen, save the spare as `update-signing-key.json` and publish: installed Beckons accept that release, which drops the old key and gets a new spare.

## What Beckon sends

Beckon has no account, no statistics and no ads. It goes online for two things:

- **Updates:** once a day it asks `api.github.com` for the newest release, and downloads that from GitHub if you let it. GitHub sees your IP address and the version you have. Turn it off under Settings > About and help > Updates.
- **Weather:** only after you type a city. The city goes to `geocoding-api.open-meteo.com`, and its coordinates to `api.open-meteo.com` when you open the notifications. Open-Meteo sees your IP address too. Empty the city to stop it.

A web search, or any other link you open from Beckon, opens in your browser, which does the rest. [Report a problem](#report-a-problem) only makes a file. To report a security problem, see [SECURITY.md](SECURITY.md).

## Crash safety

Explorer keeps running the whole time. Beckon only hides its taskbar windows and turns on taskbar auto-hide, after saving your own auto-hide setting to `%LOCALAPPDATA%\Beckon\state.toml`.

- **Normal exit, sign-out, shutdown:** the taskbar is shown again and auto-hide is put back.
- **Crash:** a panic hook and an unhandled-exception handler restore the taskbar before the process dies.
- **Watchdog:** Beckon starts a small guard process (`beckon --guard`) that waits on Beckon and pings it every 2 seconds. If Beckon exits without a clean shutdown, or does not answer for 5 seconds (a minute while it starts), the guard restores the taskbar, asks apps to re-add their tray icons, and restarts Beckon. After 3 crashes in 5 minutes it stays on the Windows taskbar and tells you where the logs are. If the guard itself is gone, Beckon starts a new one.
- **Damaged settings:** Beckon keeps a copy of the last settings, pins and zones that worked in `%LOCALAPPDATA%\Beckon\last-good`. If a file can't be read, for example after a power cut, it uses that copy, tells you, and offers to restore it. Your damaged file stays next to it as `*.damaged`.
- **Explorer restarts:** Beckon hides the new taskbar again.
- **Startup:** if the state file says the taskbar was left hidden (for example after a power cut), Beckon restores it before taking over.

Logs are in `%LOCALAPPDATA%\Beckon\logs`. Set `BECKON_LOG=debug` for more detail.

## Overlays from other programs

Overlays such as RivaTuner's frame counter draw in programs that use Direct3D, which Beckon does too. Beckon asks RivaTuner to leave it alone, so nothing needs setting up. If RivaTuner still draws on the bar, add `beckon.exe` in RivaTuner Statistics Server and set **Application detection level** to **None** (and check that `ForceHooking` isn't on in its profile). For any other overlay, exclude `beckon.exe` or turn the overlay off for it in that program's own settings. A problem report made while Beckon runs names the known overlays loaded into it.

## Report a problem

**Report a problem** (Settings > About and help, or right-click the Beckon button) makes one text file that helps someone else find out what went wrong on your PC. Beckon never sends it: read it, delete what you don't want to share, then save or copy it and send it yourself.

**Make it now** looks at the screen as it is. **In 10 seconds** closes the window and Settings first, so you can bring the problem back; open settings keep the bars up, which hides many faults. Untick **Name the programs that run** to have them numbered instead.

`beckon --report` does the same without the window (to `beckon-report.txt` in your user folder, or `beckon --report <file>`). It also works when Beckon is frozen or won't start, with a little less in it.

It holds the exact build, the Windows version, graphics driver and monitors, the settings that differ from the defaults, each monitor's windows from front to back as the full-screen check sees them (program, position, style), recent crashes and log lines, and the memory and CPU counters.

From a running Beckon it also says for each bar whether it is up, why it last came or went and what holds it, and lists the last 500 things Beckon noticed or did: focus changes, bars coming and going with the reason, panels opening and closing, full-screen apps, monitor changes. That list is kept in memory only.

It never holds window titles, notes, snippets, clipboard, searches, notification text, calendar entries, your weather city, media titles, or the names of your Wi-Fi, Bluetooth devices and profiles. Your user name and the PC's name are replaced, paths are cut down to a program's file name, and pins, folders and lists only count. Log fields that aren't known to be harmless are left out. Program names do show; `--hide-apps` numbers them instead. Crash memory dumps are never included.

For whoever reads it: `update.cmd` keeps the symbol files of the 5 newest builds in `%LOCALAPPDATA%\Beckon\symbols`, named by commit, to turn a crash address like `beckon.exe+0x1a2b3c` into a line of code.

## License

Beckon is free software under the [GNU General Public License, version 3](LICENSE): use it, change it and pass it on; if you pass on a changed Beckon, its source goes along under the same license. It comes without any warranty.
