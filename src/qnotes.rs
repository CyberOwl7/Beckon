//! Quick notes: a small window at the pointer with one multi-line note, saved
//! to `%APPDATA%\Beckon\notes.txt` as you type. Opens from the cursor menu
//! ("Quick notes") or the optional `[hotkeys] notes` hotkey. Esc or clicking
//! elsewhere closes it; the text stays.

use std::cell::RefCell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_SCROLLCARET, EM_SETLIMITTEXT, EM_SETSEL};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::theme::Theme;

const CLASS: PCWSTR = w!("Beckon.QuickNotes");
const ID_EDIT: usize = 1;
/// Saves a moment after the last keystroke.
const TIMER_SAVE: usize = 1;
/// The next try after `notes.txt` could not be written.
const SAVE_AGAIN_MS: u32 = 2000;
const W: i32 = 380;
const H: i32 = 300;
const HEADER: i32 = 34;

struct State {
    hwnd: HWND,
    edit: HWND,
    font: HFONT,
    title_font: HFONT,
    bg: HBRUSH,
    theme: Theme,
    /// Typed text that is in no file yet.
    dirty: bool,
    /// The text is in this file instead of `notes.txt`.
    aside: Option<Aside>,
    /// `notes.txt` could not be read: leave it alone.
    unreadable: bool,
    /// The last save reached no file at all; it is tried again.
    failed: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("notes.txt")
}

/// Where the note goes while `notes.txt` can't be used.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Aside {
    /// The whole note: it was read, but could not be written.
    Whole,
    /// Only new text: the note could not be read.
    Added,
}

fn aside_path(a: Aside) -> std::path::PathBuf {
    path().with_extension(match a {
        Aside::Whole => "unsaved.txt",
        Aside::Added => "added.txt",
    })
}

/// The note as opened.
#[derive(PartialEq, Debug)]
struct Loaded {
    text: String,
    /// `notes.txt` can't be read, so the text is this file's.
    aside: Option<Aside>,
    /// The text has something `notes.txt` lacks.
    dirty: bool,
}

/// Puts the note together. `main` is `notes.txt` (Err: unreadable), `whole`
/// the text kept aside when it last could not be written and whether that is
/// newer than `notes.txt`, `added` what was typed while it was unreadable.
fn compose(
    main: Result<String, ()>,
    whole: Option<(String, bool)>,
    added: Option<String>,
) -> Loaded {
    let add = |text: &mut String, more: &str| {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(more);
    };
    let Ok(mut text) = main else {
        // With both files, the next save puts both in the whole note's.
        let dirty = whole.is_some() && added.is_some();
        let (mut text, aside) = match whole {
            Some((w, _)) => (w, Aside::Whole),
            None => (String::new(), Aside::Added),
        };
        if let Some(a) = added {
            add(&mut text, &a);
        }
        return Loaded {
            text,
            aside: Some(aside),
            dirty,
        };
    };
    let dirty = whole.is_some() || added.is_some();
    match whole {
        Some((w, true)) => text = w,
        // Written elsewhere since then: keep both.
        Some((w, false)) if w != text => add(&mut text, &w),
        _ => {}
    }
    if let Some(a) = added {
        add(&mut text, &a);
    }
    Loaded {
        text,
        aside: None,
        dirty,
    }
}

fn load() -> Loaded {
    let p = path();
    let main = match std::fs::read(&p) {
        Ok(b) => Ok(match String::from_utf8(b) {
            Ok(s) => s,
            Err(e) => {
                // Not UTF-8 (saved in another encoding elsewhere): keep the
                // original before the note is saved back as UTF-8.
                let _ = std::fs::write(p.with_extension("original.txt"), e.as_bytes());
                String::from_utf8_lossy(e.as_bytes()).into_owned()
            }
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => {
            // Saving over a file we couldn't read would lose it.
            tracing::warn!("reading quick notes failed, new text is kept aside: {e}");
            Err(())
        }
    };
    let changed = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let whole = std::fs::read_to_string(aside_path(Aside::Whole))
        .ok()
        .map(|t| (t, changed(&aside_path(Aside::Whole)) >= changed(&p)));
    let added = std::fs::read_to_string(aside_path(Aside::Added))
        .ok()
        .filter(|t| !t.trim().is_empty());
    compose(main, whole, added)
}

fn dpi_of(mon: HMONITOR) -> u32 {
    let (mut x, mut y) = (96u32, 96u32);
    unsafe {
        let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(
            mon,
            windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI,
            &mut x,
            &mut y,
        );
    }
    x.max(96)
}

fn colorref(c: crate::render::Rgba) -> COLORREF {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    COLORREF(b(c.0) | (b(c.1) << 8) | (b(c.2) << 16))
}

/// Opens the note at the pointer, or closes it when it is already open.
pub fn is_open() -> bool {
    STATE.with(|s| s.try_borrow().map_or(true, |s| s.is_some()))
}

pub fn toggle(theme: Theme) {
    if STATE.with(|s| s.borrow().is_some()) {
        close();
        return;
    }
    open(theme);
}

fn open(theme: Theme) {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let mon = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let dpi = dpi_of(mon);
        let k = dpi as f32 / 96.0;
        let (w, h) = ((W as f32 * k) as i32, (H as f32 * k) as i32);
        let wa = mi.rcWork;
        let x = (p.x - w / 2).clamp(wa.left + 8, (wa.right - w - 8).max(wa.left));
        let y = (p.y - h / 2).clamp(wa.top + 8, (wa.bottom - h - 8).max(wa.top));

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS,
            w!("Quick notes"),
            WS_POPUP | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        ) else {
            return;
        };
        let dark: i32 = theme.dark as i32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            4,
        );
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const _ as *const _,
            4,
        );

        let font = CreateFontW(
            -((14.0 * k) as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let title_font = CreateFontW(
            -((13.0 * k) as i32),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let pad = (12.0 * k) as i32;
        let top = (HEADER as f32 * k) as i32;
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            None,
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WINDOW_STYLE(
                    (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN | ES_NOHIDESEL) as u32,
                ),
            pad,
            top,
            w - 2 * pad,
            h - top - pad,
            Some(hwnd),
            Some(HMENU(ID_EDIT as *mut _)),
            Some(inst.into()),
            None,
        )
        .unwrap_or_default();
        SendMessageW(
            edit,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        // Windows stops a multi-line box at about 30,000 typed characters
        // unless told otherwise; typing past that did nothing, silently.
        SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(1 << 20)), None);
        // Dark scroll bar to match.
        if theme.dark {
            let _ =
                windows::Win32::UI::Controls::SetWindowTheme(edit, w!("DarkMode_Explorer"), None);
        }
        let loaded = load();
        let text: Vec<u16> = loaded
            .text
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .encode_utf16()
            .chain([0])
            .collect();
        let _ = SetWindowTextW(edit, PCWSTR(text.as_ptr()));
        // Caret at the end.
        let len = GetWindowTextLengthW(edit);
        SendMessageW(
            edit,
            EM_SETSEL,
            Some(WPARAM(len as usize)),
            Some(LPARAM(len as isize)),
        );
        SendMessageW(edit, EM_SCROLLCARET, None, None);

        let bg = CreateSolidBrush(colorref(theme.bar_bg.with_alpha(1.0)));
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                edit,
                font,
                title_font,
                bg,
                theme,
                dirty: loaded.dirty,
                aside: loaded.aside,
                unreadable: loaded.aside.is_some(),
                failed: false,
            })
        });
        if loaded.dirty {
            save();
        }
        crate::trail::panel(hwnd, true);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
    }
}

/// Saves the note if it changed. False if its text is in no file at all.
fn save() -> bool {
    STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else {
            return false;
        };
        let Some(st) = s.as_mut() else { return true };
        // Kept aside only because writing failed: try the real file again.
        let retry = st.aside.is_some() && !st.unreadable;
        if !st.dirty && !retry {
            return true;
        }
        unsafe {
            let n = GetWindowTextLengthW(st.edit) as usize;
            let mut buf = vec![0u16; n + 1];
            let got = GetWindowTextW(st.edit, &mut buf) as usize;
            let text = String::from_utf16_lossy(&buf[..got]);
            let to = match st.aside {
                Some(a) if st.unreadable => a,
                _ => match crate::util::write_atomic(&path(), &text) {
                    Ok(()) => {
                        for a in [Aside::Whole, Aside::Added] {
                            let _ = std::fs::remove_file(aside_path(a));
                        }
                        st.dirty = false;
                        st.failed = false;
                        if st.aside.take().is_some() {
                            let _ = InvalidateRect(Some(st.hwnd), None, true);
                        }
                        return true;
                    }
                    Err(e) => {
                        if !retry {
                            tracing::warn!("saving quick notes failed: {e}");
                        }
                        SetTimer(Some(st.hwnd), TIMER_SAVE, SAVE_AGAIN_MS, None);
                        Aside::Whole
                    }
                },
            };
            // Already there from the last try.
            if st.dirty {
                match crate::util::write_atomic(&aside_path(to), &text) {
                    Ok(()) => {
                        st.dirty = false;
                        st.failed = false;
                        st.aside = Some(to);
                        if to == Aside::Whole {
                            // Already part of the whole note.
                            let _ = std::fs::remove_file(aside_path(Aside::Added));
                        }
                    }
                    Err(e) => {
                        tracing::warn!("keeping quick notes aside failed: {e}");
                        st.failed = true;
                        SetTimer(Some(st.hwnd), TIMER_SAVE, SAVE_AGAIN_MS, None);
                    }
                }
            }
            let _ = InvalidateRect(Some(st.hwnd), None, true);
        }
        !st.dirty
    })
}

/// What the note's title row says about saving.
fn hint(st: &State) -> &'static str {
    if st.failed {
        "Not saved yet · trying again"
    } else if st.unreadable {
        "Can't open your note · new text is kept"
    } else if st.aside.is_some() {
        "Note file in use · kept in a copy"
    } else {
        "Saved as you type · Esc closes"
    }
}

/// Closes the note, unless its text could not be saved anywhere.
pub fn close() {
    if !save() {
        return;
    }
    let st = STATE.with(|s| s.borrow_mut().take());
    if let Some(st) = st {
        unsafe {
            crate::trail::panel(st.hwnd, false);
            let _ = DestroyWindow(st.hwnd);
            let _ = DeleteObject(st.font.into());
            let _ = DeleteObject(st.title_font.into());
            let _ = DeleteObject(st.bg.into());
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let code = (wparam.0 >> 16) as u32;
            if (wparam.0 & 0xFFFF) == ID_EDIT && code == EN_CHANGE {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.dirty = true;
                    }
                });
                SetTimer(Some(hwnd), TIMER_SAVE, 600, None);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SAVE => {
            let _ = KillTimer(Some(hwnd), TIMER_SAVE);
            save();
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            STATE.with(|s| {
                let s = s.borrow();
                match s.as_ref() {
                    Some(st) => {
                        SetTextColor(hdc, colorref(st.theme.text));
                        SetBkColor(hdc, colorref(st.theme.bar_bg.with_alpha(1.0)));
                        LRESULT(st.bg.0 as isize)
                    }
                    None => LRESULT(0),
                }
            })
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            STATE.with(|s| {
                if let Some(st) = s.borrow().as_ref() {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.bg);
                    let k = dpi_of(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)) as f32 / 96.0;
                    let old = SelectObject(hdc, st.title_font.into());
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, colorref(st.theme.text_dim));
                    let mut tr = RECT {
                        left: (12.0 * k) as i32,
                        top: 0,
                        right: rc.right - (12.0 * k) as i32,
                        bottom: (HEADER as f32 * k) as i32,
                    };
                    let mut title: Vec<u16> = "Quick notes".encode_utf16().collect();
                    DrawTextW(
                        hdc,
                        &mut title,
                        &mut tr,
                        DT_SINGLELINE | DT_VCENTER | DT_LEFT,
                    );
                    let mut hint: Vec<u16> = hint(st).encode_utf16().collect();
                    DrawTextW(
                        hdc,
                        &mut hint,
                        &mut tr,
                        DT_SINGLELINE | DT_VCENTER | DT_RIGHT,
                    );
                    SelectObject(hdc, old);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE {
                // Clicking elsewhere closes it (after this message returns).
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            close();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Esc in the note closes it; Ctrl+A selects all (the EDIT control doesn't).
/// Call from the message loop before dispatching; true when handled.
pub fn pre_translate(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN {
        return false;
    }
    let edit = STATE.with(|s| s.borrow().as_ref().map(|st| st.edit));
    let Some(edit) = edit else { return false };
    if msg.hwnd != edit {
        return false;
    }
    unsafe {
        match VIRTUAL_KEY(msg.wParam.0 as u16) {
            VK_ESCAPE => {
                close();
                true
            }
            VK_A if GetKeyState(VK_CONTROL.0 as i32) < 0 => {
                SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(t: &str, newer: bool) -> Option<(String, bool)> {
        Some((t.into(), newer))
    }

    #[test]
    fn puts_a_note_together() {
        let l = compose(Ok("a".into()), None, None);
        assert_eq!((l.text.as_str(), l.aside, l.dirty), ("a", None, false));
        // Could not be written last time: the copy is the newer note.
        let l = compose(Ok("a".into()), whole("a b", true), None);
        assert_eq!((l.text.as_str(), l.dirty), ("a b", true));
        // Unless the file was changed elsewhere since: keep both.
        let l = compose(Ok("new".into()), whole("a b", false), None);
        assert_eq!(l.text, "new\na b");
        // Typed while it could not be read.
        let l = compose(Ok("a\n".into()), None, Some("more".into()));
        assert_eq!((l.text.as_str(), l.dirty), ("a\nmore", true));
    }

    #[test]
    fn an_unreadable_note_is_left_alone() {
        let l = compose(Err(()), None, None);
        assert_eq!((l.text.as_str(), l.aside), ("", Some(Aside::Added)));
        let l = compose(Err(()), None, Some("more".into()));
        assert_eq!((l.text.as_str(), l.aside), ("more", Some(Aside::Added)));
        let l = compose(Err(()), whole("a b", true), Some("more".into()));
        assert_eq!(
            (l.text.as_str(), l.aside, l.dirty),
            ("a b\nmore", Some(Aside::Whole), true)
        );
    }
}
