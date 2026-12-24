//! Notification pop-ups while Beckon is the shell.
//!
//! Without Explorer, ShellExperienceHost runs but may not draw Windows' own
//! banners. Beckon checks for new notifications every few seconds; for a new
//! one it waits a moment, looks for a visible banner window of
//! ShellExperienceHost, and only if there is none shows the newest in a small
//! card above the bar. Clicking it opens Beckon's notification panel; the
//! notifications stay there either way.

use std::cell::RefCell;
use std::collections::HashSet;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notify::{Access, Note};
use crate::render::RectF;
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Toast";
const TIMER_HIDE: usize = 1;
const TIMER_CHECK: usize = 2;
/// How long Windows gets to draw its own banner before Beckon shows its card.
const CHECK_MS: u32 = 1200;
const STAY_MS: u32 = 6000;
const W: f32 = 360.0;
const H: f32 = 84.0;
/// How often to look for new notifications while the fallback is needed.
pub const POLL_MS: u32 = 3000;

struct Toast {
    popup: Popup,
    /// Shown and not on its way out.
    up: bool,
    note: Option<Note>,
    more: usize,
    /// A new notification waiting for the banner check.
    pending: Option<(Note, usize)>,
}

#[derive(Default)]
struct Seen {
    ids: HashSet<u32>,
    primed: bool,
}

thread_local! {
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
    static SEEN: RefCell<Seen> = RefCell::new(Seen::default());
}

/// True when Beckon watches for notifications to pop up: it is the shell and
/// it can read notifications.
fn needed() -> bool {
    crate::shell::active() && crate::notify::access() == Access::Allowed
}

/// True while ShellExperienceHost shows a window (its notification banner):
/// a visible, uncloaked CoreWindow of that process.
fn windows_banner_visible() -> bool {
    let pids = crate::shell::pids_named("ShellExperienceHost.exe");
    if pids.is_empty() {
        return false;
    }
    struct Ctx {
        pids: Vec<u32>,
        found: bool,
    }
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::core::BOOL {
        let ctx = &mut *(l.0 as *mut Ctx);
        if !IsWindowVisible(h).as_bool() {
            return true.into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if !ctx.pids.contains(&pid) || crate::util::class_name(h) != "Windows.UI.Core.CoreWindow" {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            h,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            4,
        );
        let mut r = windows::Win32::Foundation::RECT::default();
        let _ = GetWindowRect(h, &mut r);
        if cloaked == 0 && r.right > r.left && r.bottom > r.top {
            ctx.found = true;
            return false.into();
        }
        true.into()
    }
    let mut ctx = Ctx { pids, found: false };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.found
}

/// Called on a timer in shell mode: asks for the current notifications.
/// Returns how long to wait before the next call, in ms.
pub fn tick(main: HWND) -> u32 {
    // With Windows' change events the worker hears about new notes itself.
    if needed() && !crate::notify::events_live() {
        crate::notify::check(main);
        // Slower while nothing would pop up, or while reading keeps failing.
        let quiet = crate::gamemode::fullscreen_now() || crate::toggles::dnd() == Some(true);
        crate::notify::check_gap_ms(quiet)
    } else if crate::notify::events_live() {
        // Nothing to ask for, and that stays so: look again rarely.
        60_000
    } else {
        // Not allowed to read notifications (yet): that can change soon
        // after sign-in, so look again before long.
        10_000
    }
}

/// Called with every fresh notification list. The first list only records
/// what is already there; later ones pop up whatever is new.
pub fn on_list(notes: &[Note]) {
    if !needed() {
        tracing::debug!(
            shell = crate::shell::active(),
            access = ?crate::notify::access(),
            "toast: list ignored (pop-ups not needed)"
        );
        return;
    }
    let fresh: Vec<Note> = SEEN.with(|s| {
        let mut s = s.borrow_mut();
        let new: Vec<Note> = if s.primed {
            notes
                .iter()
                .filter(|n| !s.ids.contains(&n.id))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        s.ids = notes.iter().map(|n| n.id).collect();
        s.primed = true;
        new
    });
    if let Some(newest) = fresh.iter().max_by_key(|n| n.time).cloned() {
        let fullscreen = crate::gamemode::fullscreen_now();
        let dnd = crate::toggles::dnd();
        tracing::info!(
            new = fresh.len(),
            app = %newest.app,
            fullscreen,
            ?dnd,
            "toast: new notification"
        );
        if fullscreen || dnd == Some(true) {
            tracing::info!("toast: not shown (full screen or do not disturb)");
        } else {
            // Give Windows a moment to draw its own banner first.
            let more = fresh.len() - 1;
            if let Some(h) = ensure() {
                with(|t| t.pending = Some((newest, more)));
                unsafe {
                    SetTimer(Some(h), TIMER_CHECK, CHECK_MS, None);
                }
            } else {
                tracing::warn!("toast: could not create the pop-up window");
            }
        }
    }
}

/// The id of a card that shows a tray balloon tip, not a notification.
const BALLOON_ID: u32 = u32::MAX;

/// A balloon tip from a tray icon. Explorer shows these; as the shell Beckon
/// does, as a card like a notification's. Not shown over a full-screen app
/// or while do not disturb is on, like other pop-ups.
pub fn balloon(app: &str, title: &str, body: &str) {
    if !crate::shell::active() {
        return;
    }
    if crate::gamemode::fullscreen_now() || crate::toggles::dnd() == Some(true) {
        tracing::info!("balloon tip not shown (full screen or do not disturb)");
        return;
    }
    let (title, body) = if title.trim().is_empty() {
        (body, "")
    } else {
        (title, body)
    };
    show(
        Note {
            id: BALLOON_ID,
            app: if app.is_empty() {
                "App".into()
            } else {
                app.into()
            },
            app_id: String::new(),
            title: title.trim().to_string(),
            body: body.trim().to_string(),
            time: 0,
        },
        0,
    );
}

fn with<R>(f: impl FnOnce(&mut Toast) -> R) -> Option<R> {
    TOAST.with(|t| t.try_borrow_mut().ok()?.as_mut().map(f))
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|t| t.popup.hwnd) {
        return Some(h);
    }
    let popup = Popup::create(
        CLASS,
        Some(wndproc),
        WS_EX_NOACTIVATE,
        Theme::current(crate::config::ThemeMode::System, false),
    )?;
    let hwnd = popup.hwnd;
    TOAST.with(|t| {
        *t.borrow_mut() = Some(Toast {
            popup,
            up: false,
            note: None,
            more: 0,
            pending: None,
        })
    });
    Some(hwnd)
}

fn show(note: Note, more: usize) {
    let Some(hwnd) = ensure() else { return };
    // The primary monitor, where the main bar and the clock are.
    let (work, dpi) = trayui::monitor_at(POINT { x: 0, y: 0 });
    let s = dpi as f32 / 96.0;
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    let margin = (16.0 * s).round() as i32;
    let bar_room = (80.0 * s).round() as i32;
    let x = work.right - w - margin;
    let y = work.bottom - bar_room - h;
    with(|t| {
        // The window is kept, and the colors may have changed since the last one.
        t.popup.theme = Theme::current(crate::bar::theme_mode(), false);
        t.popup.dpi = dpi;
        t.popup.size = (w, h);
        t.note = Some(note);
        t.more = more;
        t.up = true;
    });
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        SetTimer(Some(hwnd), TIMER_HIDE, STAY_MS, None);
    }
    paint();
    let motion = with(|t| t.popup.motion()).flatten();
    let rise = crate::panel::rise_up(s);
    crate::panel::show(
        hwnd,
        SW_SHOWNOACTIVATE,
        motion,
        rise,
        crate::anim::PANEL_IN_MS,
    );
}

fn hide() {
    crate::app::schedule_trim();
    let popup = with(|t| {
        unsafe {
            let _ = KillTimer(Some(t.popup.hwnd), TIMER_HIDE);
        }
        t.up = false;
        (t.popup.hwnd, t.popup.motion())
    });
    if let Some((hwnd, motion)) = popup {
        crate::panel::leave(hwnd, motion, crate::anim::POPUP_OUT_MS);
    }
}

fn paint() {
    with(|t| {
        let Some(note) = t.note.clone() else { return };
        let theme = t.popup.theme;
        let dpi = t.popup.dpi;
        let more = t.more;
        if let Some(surf) = t.popup.surface() {
            surf.draw(dpi as f32, |p| {
                let r = RectF::new(0.0, 0.0, W, H);
                p.fill_round_rect(r, 10.0, trayui::panel(&theme));
                p.stroke_round_rect(r, 10.0, theme.bar_border, 1.0);
                let app = if more > 0 {
                    format!("{} · +{more} more", note.app)
                } else {
                    note.app.clone()
                };
                p.text(
                    &app,
                    RectF::new(14.0, 8.0, W - 28.0, 16.0),
                    11.0,
                    400,
                    false,
                    theme.text_dim,
                );
                p.text(
                    &note.title,
                    RectF::new(14.0, 26.0, W - 28.0, 20.0),
                    13.0,
                    600,
                    false,
                    theme.text,
                );
                p.text(
                    &note.body,
                    RectF::new(14.0, 48.0, W - 28.0, 30.0),
                    12.0,
                    400,
                    false,
                    theme.text,
                );
            });
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wparam.0 == TIMER_CHECK => {
            let _ = KillTimer(Some(hwnd), TIMER_CHECK);
            if let Some((note, more)) = with(|t| t.pending.take()).flatten() {
                if windows_banner_visible() {
                    tracing::info!("toast: Windows showed its own banner");
                } else {
                    tracing::info!("toast: shown");
                    show(note, more);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            hide();
            LRESULT(0)
        }
        // On its way out it is only a picture: a double click must not open
        // the notifications and close them again.
        WM_LBUTTONUP | WM_RBUTTONUP if with(|t| t.up) != Some(true) => LRESULT(0),
        WM_LBUTTONUP => {
            hide();
            if with(|t| t.note.as_ref().is_some_and(|n| n.id == BALLOON_ID)) == Some(true) {
                // A balloon tip is not in the notification panel.
                return LRESULT(0);
            }
            let mut r = windows::Win32::Foundation::RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            let anchor = POINT {
                x: r.right,
                y: r.bottom,
            };
            let theme = with(|t| t.popup.theme)
                .unwrap_or_else(|| Theme::current(crate::config::ThemeMode::System, false));
            crate::notes::toggle(anchor, true, theme, crate::app::main_hwnd());
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            hide();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden popup's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|t| t.popup.trim());
}
