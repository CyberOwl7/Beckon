# Beckon

A sleek, efficient, ultrawide-friendly replacement for the Windows 11 taskbar, with a menu you summon to your mouse cursor.

Beckon is written in Rust on Microsoft's [`windows`](https://crates.io/crates/windows) crate. It ships as one portable `.exe` and needs no admin rights.

## Status

Beckon is being built in seven milestones. Each lands as its own pull request.

| Milestone | What it adds | Status |
| --- | --- | --- |
| 1. Foundation | Message loop, config with hot reload, hotkeys, mouse triggers, taskbar hide/restore, crash safety | This PR |
| 2. Renderer and bar | Direct2D/DirectComposition UI, a bar on every monitor (docked or floating), clock | Next |
| 3. Window tracking | Task buttons, per-monitor task lists, centered task area | Planned |
| 4. Cursor menu | Menu at the cursor: search, open windows, launcher | Planned |
| 5. Quick settings | Volume, brightness, media, theme, power, snapping | Planned |
| 6. Zones | FancyZones-style layouts, drag + right-click trigger | Planned |
| 7. Tray and notifications | Tray icon hosting, notification center | Planned |

After milestone 1, Beckon hides the Windows taskbar and listens for its triggers, but has no UI of its own yet. Triggers are written to the log.

## Build and run

```powershell
cargo build --release
.\target\release\beckon.exe
```

Command line:

| Command | What it does |
| --- | --- |
| `beckon` | Start Beckon (hides the Windows taskbar) |
| `beckon --restore` | Bring the Windows taskbar back and pause Beckon |
| `beckon --quit` | Quit a running Beckon cleanly (the taskbar comes back) |

## Triggers

| Default | Action |
| --- | --- |
| Double-click the mouse wheel | Menu at the cursor |
| While dragging a window with the left button, click right | Show zones |
| `Alt` + `` ` `` | Menu at the cursor |
| `Alt` + `Shift` + `W` / `Q` / `A` / `L` | Menu: windows / quick settings / apps / layout |
| `Ctrl` + `Alt` + `Shift` + `B` | Escape hatch: bring the Windows taskbar back and pause Beckon (press again to resume) |

For the wheel double-click, the first middle click still reaches the app under the cursor, so middle-click on links and tabs keeps working. Only the second click is used by Beckon.

## Settings

Settings live in `%APPDATA%\Beckon\config.toml`, created with defaults on first run. Saved changes apply right away.

```toml
[general]
replace_taskbar = true      # false keeps the Windows taskbar
restart_after_crash = true

[hotkeys]                   # "" turns a hotkey off
menu = "Alt+`"
windows = "Alt+Shift+W"
quick_settings = "Alt+Shift+Q"
apps = "Alt+Shift+A"
layout = "Alt+Shift+L"
escape_hatch = "Ctrl+Alt+Shift+B"

[mouse]
wheel_double_click = true
zone_right_click = true
```

## Crash safety

Explorer keeps running the whole time. Beckon only hides its taskbar windows and turns on taskbar auto-hide, after saving your own auto-hide setting to `%LOCALAPPDATA%\Beckon\state.toml`.

- **Normal exit, sign-out, shutdown:** the taskbar is shown again and auto-hide is put back.
- **Crash:** a panic hook and an unhandled-exception handler restore the taskbar before the process dies.
- **Watchdog:** Beckon starts a small guard process (`beckon --guard`) that waits on Beckon and pings it every 2 seconds. If Beckon exits without a clean shutdown, or does not answer for 5 seconds, the guard restores the taskbar, asks apps to re-add their tray icons, and restarts Beckon. After 3 crashes in 5 minutes it stays on the Windows taskbar and tells you where the logs are.
- **Explorer restarts:** Beckon hides the new taskbar again.
- **Startup:** if the state file says the taskbar was left hidden (for example after a power cut), Beckon restores it before taking over.

Logs are in `%LOCALAPPDATA%\Beckon\logs`. Set `BECKON_LOG=debug` for more detail.
