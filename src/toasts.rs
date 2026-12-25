//! Notification pop-ups while Beckon is the shell.
//!
//! Without Explorer, ShellExperienceHost runs but may not draw Windows' own
//! banners. Beckon checks for new notifications every few seconds; for a new
//! one it waits a moment, looks for a visible banner window of
//! ShellExperienceHost, and only if there is none shows the newest in a small
//! card above the bar. It stays while the pointer is on it. Clicking it
//! brings up the app it is from, its X closes it; the notifications stay in
//! Beckon's notification panel either way.

use std::cell::RefCell;
use std::collections::HashSet;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notify::{Access, Note};
use crate::render::{Lines, RectF};
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Toast";
const TIMER_HIDE: usize = 1;
const TIMER_CHECK: usize = 2;
/// How long Windows gets to draw its own banner before Beckon shows its card.
const CHECK_MS: u32 = 1200;
const STAY_MS: u32 = 6000;
/// How long it still stays once the pointer has left it.
const LEFT_MS: u32 = 2000;
const W: f32 = 360.0;
/// With one line of text; each further one adds `line_h`.
const H: f32 = 84.0;
const MOST_LINES: usize = 3;
const WM_MOUSELEAVE: u32 = 0x02A3;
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
    /// One that came while the pointer was on the card. It is shown next, so
    /// that a click never lands on another one than was read.
    waiting: Option<(Note, usize)>,
    lines: Lines,
    /// Where the pointer was when the card came up: only a pointer that moved
    /// since is on the card on purpose.
    came_at: POINT,
    hover: bool,
    on_x: bool,
    /// The button went down on the card, and if that was on the X.
    down: Option<bool>,
}

fn line_h() -> f32 {
    16.0 * crate::render::text_scale().max(1.0)
}

/// Its X, shown while the pointer is on the card.
fn x_rect() -> RectF {
    RectF::new(W - 34.0, 5.0, 28.0, 24.0)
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
/// a visible, uncloaked CoreWindow of that process. EnumWindows leaves these
/// windows out, FindWindowExW finds them.
fn windows_banner_visible() -> bool {
    let mut after: Option<HWND> = None;
    unsafe {
        // Bounded: windows change places while they are gone through.
        for _ in 0..500 {
            match FindWindowExW(None, after, w!("Windows.UI.Core.CoreWindow"), None) {
                Ok(h) if !h.is_invalid() => after = Some(h),
                _ => return false,
            }
            if after.is_some_and(|h| is_banner(h)) {
                return true;
            }
        }
    }
    false
}

/// Whether a banner window this many pixels high shows a notification. Windows
/// opens the window also for an app whose banners are off, but leaves it empty
/// and 31 DIPs high; with something in it, it is about 150.
fn shows_text(height: i32, dpi: u32) -> bool {
    height as f32 > 60.0 * dpi.max(96) as f32 / 96.0
}

/// Whether this CoreWindow is on screen, shows something and is
/// ShellExperienceHost's.
unsafe fn is_banner(h: HWND) -> bool {
    if !IsWindowVisible(h).as_bool() || crate::winlist::is_cloaked(h) {
        return false;
    }
    let mut r = windows::Win32::Foundation::RECT::default();
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(h);
    if GetWindowRect(h, &mut r).is_err() || r.right <= r.left || !shows_text(r.bottom - r.top, dpi)
    {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    crate::util::exe_of_pid(pid).is_some_and(|p| {
        std::path::Path::new(&p)
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("ShellExperienceHost.exe"))
    })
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
        } else if windows_banner_visible() {
            // Looked for now as well: it can be closed before the check below.
            tracing::info!("toast: Windows shows its own banner");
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
    offer(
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
        Theme::current(crate::bar::theme_mode(), false),
    )?;
    let hwnd = popup.hwnd;
    TOAST.with(|t| {
        *t.borrow_mut() = Some(Toast {
            popup,
            up: false,
            note: None,
            more: 0,
            pending: None,
            waiting: None,
            lines: [].into(),
            came_at: POINT::default(),
            hover: false,
            on_x: false,
            down: None,
        })
    });
    Some(hwnd)
}

/// Shows a notification, now or once the pointer is off the one before it.
fn offer(note: Note, more: usize) {
    if with(|t| t.up && t.hover) != Some(true) {
        show(note, more);
        return;
    }
    with(|t| {
        let before = t.waiting.take().map_or(0, |(_, more)| more + 1);
        t.waiting = Some((note, more + before));
    });
}

/// The notification that was waiting for the pointer, if there is one.
fn show_waiting() -> bool {
    let next = with(|t| t.waiting.take()).flatten();
    let Some((note, more)) = next else {
        return false;
    };
    show(note, more);
    true
}

fn show(note: Note, more: usize) {
    let Some(hwnd) = ensure() else { return };
    // The primary monitor, where the main bar and the clock are.
    let (work, dpi) = trayui::monitor_at(POINT { x: 0, y: 0 });
    let s = dpi as f32 / 96.0;
    let lines = crate::render::wrap(&note.body, 12.0, 400, W - 28.0, MOST_LINES);
    let tall = H + lines.len().saturating_sub(1) as f32 * line_h();
    let (w, h) = ((W * s).round() as i32, (tall * s).round() as i32);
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
        t.lines = lines;
        t.more = more;
        t.up = true;
        t.came_at = crate::util::pointer();
        t.hover = false;
        t.on_x = false;
        t.down = None;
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
        t.hover = false;
        t.down = None;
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
        let lines = t.lines.clone();
        let (hover, on_x) = (t.hover, t.on_x);
        let tall = t.popup.size.1 as f32 / t.popup.scale();
        if let Some(surf) = t.popup.surface() {
            surf.draw(dpi as f32, |p| {
                let r = RectF::new(0.0, 0.0, W, tall);
                p.fill_round_rect(r, 10.0, trayui::panel(&theme));
                if hover {
                    p.fill_round_rect(r, 10.0, theme.hover.fade(0.5));
                }
                p.stroke_round_rect(r, 10.0, theme.bar_border, 1.0);
                let app = if more > 0 {
                    format!("{} · +{more} more", note.app)
                } else {
                    note.app.clone()
                };
                p.text(
                    &app,
                    RectF::new(14.0, 8.0, W - 28.0 - 24.0, 16.0),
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
                for (i, line) in lines.iter().enumerate() {
                    p.text(
                        line,
                        RectF::new(14.0, 52.0 + i as f32 * line_h(), W - 28.0, 22.0),
                        12.0,
                        400,
                        false,
                        theme.text,
                    );
                }
                if hover {
                    let x = x_rect();
                    if on_x {
                        p.fill_round_rect(x, 6.0, theme.pressed);
                    }
                    p.glyph('\u{E711}', x, 10.0, theme.text);
                }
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
                    offer(note, more);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            hide();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let changed = with(|t| {
                let at = crate::util::pointer();
                if !t.up || (!t.hover && at == t.came_at) {
                    return false;
                }
                let (x, y) = t.popup.dip(lparam);
                let on_x = x_rect().contains(x, y);
                if !t.hover {
                    // It stays until the pointer leaves. If Windows won't tell
                    // when that is, it goes as usual.
                    if !crate::util::track_leave(hwnd) {
                        return false;
                    }
                    let _ = KillTimer(Some(hwnd), TIMER_HIDE);
                }
                let changed = !t.hover || t.on_x != on_x;
                (t.hover, t.on_x) = (true, on_x);
                changed
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let was = with(|t| {
                (t.on_x, t.down) = (false, None);
                std::mem::take(&mut t.hover) && t.up
            });
            if was == Some(true) && !show_waiting() {
                SetTimer(Some(hwnd), TIMER_HIDE, LEFT_MS, None);
                paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            with(|t| {
                let (x, y) = t.popup.dip(lparam);
                t.down = t.up.then(|| x_rect().contains(x, y));
            });
            LRESULT(0)
        }
        // On its way out it is only a picture: a double click must not open
        // the notifications and close them again.
        WM_LBUTTONUP | WM_RBUTTONUP if with(|t| t.up) != Some(true) => LRESULT(0),
        WM_LBUTTONUP => {
            let clicked = with(|t| {
                let (x, y) = t.popup.dip(lparam);
                let on_x = x_rect().contains(x, y);
                // A click that began elsewhere isn't meant for the card.
                (t.down.take()? == on_x).then_some(on_x)
            });
            let Some(on_x) = clicked.flatten() else {
                return LRESULT(0);
            };
            let note = with(|t| t.note.clone()).flatten();
            if !show_waiting() {
                hide();
            }
            let Some(note) = note.filter(|n| !on_x && n.id != BALLOON_ID) else {
                // A balloon tip is not in the notification panel.
                return LRESULT(0);
            };
            if !note.app_id.is_empty() {
                crate::appgroup::open_app(&note.app_id);
                return LRESULT(0);
            }
            // Who sent it isn't known: the panel shows it at least.
            let mut r = windows::Win32::Foundation::RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            let anchor = POINT {
                x: r.right,
                y: r.bottom,
            };
            let theme = with(|t| t.popup.theme)
                .unwrap_or_else(|| Theme::current(crate::bar::theme_mode(), false));
            crate::notes::toggle(anchor, true, theme, crate::app::main_hwnd());
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            if !show_waiting() {
                hide();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden popup's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|t| t.popup.trim());
}

#[cfg(test)]
mod tests {
    use super::shows_text;

    #[test]
    fn an_empty_banner_window_is_no_banner() {
        // As measured at 100%, and the same at 200%.
        assert!(!shows_text(31, 96) && shows_text(152, 96));
        assert!(!shows_text(62, 192) && shows_text(304, 192));
    }
}
