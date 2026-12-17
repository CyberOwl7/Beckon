//! Notification pop-ups while Beckon is the shell, only as a fallback.
//!
//! Windows draws toasts in ShellExperienceHost, which ShellAppRuntime starts
//! when Explorer is gone. If it is not running, nobody would show them, so
//! Beckon checks for new notifications every few seconds and shows the newest
//! in a small card above the bar for a few seconds. Clicking it opens Beckon's
//! notification panel; the notifications stay there either way.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notify::{Access, Note};
use crate::render::RectF;
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Toast";
const TIMER_HIDE: usize = 1;
const STAY_MS: u32 = 6000;
const W: f32 = 360.0;
const H: f32 = 84.0;
/// How often to look for new notifications while the fallback is needed.
pub const POLL_MS: u32 = 3000;
/// How often to check whether ShellExperienceHost is running.
const HOST_CHECK: Duration = Duration::from_secs(30);

struct Toast {
    popup: Popup,
    note: Option<Note>,
    more: usize,
}

#[derive(Default)]
struct Seen {
    ids: HashSet<u32>,
    primed: bool,
    host_checked: Option<Instant>,
    host_running: bool,
}

thread_local! {
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
    static SEEN: RefCell<Seen> = RefCell::new(Seen::default());
}

/// True when Beckon should show pop-ups itself: it is the shell, it can read
/// notifications, and Windows' own pop-up host is not running.
fn needed() -> bool {
    if !crate::shell::active() || crate::notify::access() != Access::Allowed {
        return false;
    }
    SEEN.with(|s| {
        let mut s = s.borrow_mut();
        if s.host_checked.is_none_or(|t| t.elapsed() > HOST_CHECK) {
            s.host_running = crate::shell::is_running("ShellExperienceHost.exe");
            s.host_checked = Some(Instant::now());
            if !s.host_running {
                tracing::info!(
                    "ShellExperienceHost not running; Beckon shows notification pop-ups"
                );
            }
        }
        !s.host_running
    })
}

/// Called every POLL_MS in shell mode: asks for the current notifications.
pub fn tick(main: HWND) {
    if needed() {
        crate::notify::fetch(main);
    }
}

/// Called with every fresh notification list. The first list only records
/// what is already there; later ones pop up whatever is new.
pub fn on_list(notes: &[Note]) {
    if !needed() {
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
        if !crate::gamemode::fullscreen_now() && crate::toggles::dnd() != Some(true) {
            show(newest, fresh.len() - 1);
        }
    }
}

fn with<R>(f: impl FnOnce(&mut Toast) -> R) -> Option<R> {
    TOAST.with(|t| t.try_borrow_mut().ok()?.as_mut().map(f))
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|t| t.popup.hwnd) {
        return Some(h);
    }
    trayui::register(CLASS, Some(wndproc)).ok()?;
    let hwnd = trayui::create(CLASS, WS_EX_NOACTIVATE).ok()?;
    TOAST.with(|t| {
        *t.borrow_mut() = Some(Toast {
            popup: Popup {
                hwnd,
                surface: None,
                dpi: 96,
                size: (1, 1),
                theme: Theme::current(crate::config::ThemeMode::System, false),
            },
            note: None,
            more: 0,
        })
    });
    Some(hwnd)
}

fn show(note: Note, more: usize) {
    let Some(hwnd) = ensure() else { return };
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let (work, dpi) = trayui::monitor_at(pt);
    let s = dpi as f32 / 96.0;
    let (w, h) = ((W * s).round() as i32, (H * s).round() as i32);
    let margin = (16.0 * s).round() as i32;
    let bar_room = (80.0 * s).round() as i32;
    let x = work.right - w - margin;
    let y = work.bottom - bar_room - h;
    with(|t| {
        t.popup.dpi = dpi;
        t.popup.size = (w, h);
        t.note = Some(note);
        t.more = more;
    });
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(Some(hwnd), TIMER_HIDE, STAY_MS, None);
    }
    paint();
}

fn hide() {
    with(|t| unsafe {
        let _ = KillTimer(Some(t.popup.hwnd), TIMER_HIDE);
        let _ = ShowWindow(t.popup.hwnd, SW_HIDE);
    });
}

fn paint() {
    with(|t| {
        let Some(note) = t.note.clone() else { return };
        let theme = t.popup.theme;
        let dpi = t.popup.dpi;
        let more = t.more;
        if let Some(surf) = trayui::ensure_surface(&mut t.popup) {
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
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            hide();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            hide();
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
