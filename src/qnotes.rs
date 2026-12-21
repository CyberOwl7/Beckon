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
    dirty: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("notes.txt")
}

/// The note file exists but couldn't be read: don't save over it.
static READ_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn load() -> String {
    READ_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
    let p = path();
    let bytes = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return String::new(),
        Err(e) => {
            // Saving over a file we couldn't read would lose it.
            tracing::warn!("reading quick notes failed, not saving this time: {e}");
            READ_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
            return String::new();
        }
    };
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            // Not UTF-8 (saved in another encoding elsewhere): keep the
            // original before the note is saved back as UTF-8.
            let _ = std::fs::write(p.with_extension("original.txt"), e.as_bytes());
            String::from_utf8_lossy(e.as_bytes()).into_owned()
        }
    }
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
        let text: Vec<u16> = load()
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
                dirty: false,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(edit));
    }
}

fn save() {
    STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else {
            return;
        };
        let Some(st) = s.as_mut() else { return };
        if !st.dirty || READ_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        st.dirty = false;
        unsafe {
            let n = GetWindowTextLengthW(st.edit) as usize;
            let mut buf = vec![0u16; n + 1];
            let got = GetWindowTextW(st.edit, &mut buf) as usize;
            let text = String::from_utf16_lossy(&buf[..got]);
            if let Err(e) = crate::util::write_atomic(&path(), text) {
                tracing::warn!("saving quick notes failed: {e}");
            }
        }
    });
}

pub fn close() {
    save();
    let st = STATE.with(|s| s.borrow_mut().take());
    if let Some(st) = st {
        unsafe {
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
                    let mut hint: Vec<u16> =
                        "Saved as you type · Esc closes".encode_utf16().collect();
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
