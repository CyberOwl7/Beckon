//! The "Report a problem" window: first what went wrong and when to look,
//! then the finished text, to read, change, save or copy. Nothing is sent.
//!
//! Plain Windows controls, so the report can be read, selected and edited
//! like in any text editor.

use std::cell::RefCell;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    SetWindowTheme, DRAWITEMSTRUCT, EM_SETLIMITTEXT, EM_SETSEL, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::Rgba;
use crate::theme::Theme;

const CLASS: PCWSTR = w!("Beckon.Report");
const TIMER_LOOK: usize = 1;
/// Time to bring the problem back before the report looks.
const DELAY_MS: u32 = 10_000;

// Control IDs. Esc in a dialog sends IDCANCEL, which is 2.
const NOTE: usize = 10;
const APPS: usize = 11;
const NOW: usize = 12;
const LATER: usize = 13;
const TEXT: usize = 20;
const SAVE: usize = 21;
const COPY: usize = 22;
const BACK: usize = 23;

/// Controls of the first page and of the second one.
const ASK: [usize; 4] = [NOTE, APPS, NOW, LATER];
const READ: [usize; 4] = [TEXT, SAVE, COPY, BACK];

const NOTE_HINT: &str = "What went wrong, and what did you do just before? (optional)";
const ABOUT: &str =
    "Beckon writes one text file about itself and this PC, for someone who can help. \
You read it first. Beckon doesn't send it to anyone.";
const DELAY_HINT: &str = "With \"In 10 seconds\" this window and Beckon's settings close, so you can \
bring the problem back on the screen. Then the report opens here. Open settings change how the bars behave.";
const READ_HINT: &str =
    "Read it and delete anything you don't want to share. Then save or copy it, \
and send it yourself.";

struct State {
    hwnd: HWND,
    theme: Theme,
    /// Text, headings and the report itself.
    fonts: [HFONT; 3],
    /// Window and text boxes.
    brushes: [HBRUSH; 2],
    reading: bool,
    hide_apps: bool,
    /// What the last button did, on the second page.
    done: String,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

fn window() -> Option<HWND> {
    with(|s| s.hwnd)
}

fn mix(a: Rgba, b: Rgba, part: f32) -> Rgba {
    let m = |x: f32, y: f32| x + (y - x) * part;
    Rgba(m(a.0, b.0), m(a.1, b.1), m(a.2, b.2), 1.0)
}

fn colorref(c: Rgba) -> COLORREF {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    COLORREF(b(c.0) | (b(c.1) << 8) | (b(c.2) << 16))
}

/// The text boxes stand out a little from the window.
fn box_color(t: &Theme) -> Rgba {
    mix(t.bar_bg, t.text, 0.06)
}

fn font(px: i32, weight: FONT_WEIGHT, face: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        )
    }
}

fn fonts(dpi: u32) -> [HFONT; 3] {
    let px = |dips: u32| (dips * dpi / 96) as i32;
    [
        font(px(14), FW_NORMAL, w!("Segoe UI")),
        font(px(14), FW_SEMIBOLD, w!("Segoe UI")),
        font(px(13), FW_NORMAL, w!("Consolas")),
    ]
}

pub fn is_open() -> bool {
    window().is_some()
}

/// Opens the window, or brings it to the front.
pub fn open() {
    if let Some(h) = window() {
        // Waiting to look: that comes first.
        if unsafe { IsWindowVisible(h) }.as_bool() {
            crate::winlist::activate(h);
        }
        return;
    }
    let mode = crate::config::Config::load().unwrap_or_default().bar.theme;
    match create(Theme::current(mode, false)) {
        Ok(hwnd) => {
            crate::trail::panel(hwnd, true);
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            crate::winlist::activate(hwnd);
            focus(NOTE);
        }
        Err(e) => tracing::error!("could not open the report window: {e}"),
    }
}

fn create(theme: Theme) -> windows::core::Result<HWND> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(inst.into()), PCWSTR(1 as _)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // Centered on the pointer's monitor.
        let mon = MonitorFromPoint(crate::util::pointer(), MONITOR_DEFAULTTONEAREST);
        let m = crate::monitors::all().into_iter().find(|m| m.handle == mon);
        let (work, dpi) = m.map_or(
            (
                RECT {
                    left: 0,
                    top: 0,
                    right: 1280,
                    bottom: 720,
                },
                96,
            ),
            |m| (m.work, m.dpi),
        );
        let px = |dips: i32| dips * dpi as i32 / 96;
        let (w, h) = (
            px(760).min(work.right - work.left),
            px(560).min(work.bottom - work.top),
        );
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("Report a problem"),
            // No minimize button: Beckon's windows aren't on the bar.
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MAXIMIZEBOX | WS_CLIPCHILDREN,
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
            w,
            h,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        let dark = theme.dark as i32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const _,
            4,
        );
        let edit = WS_VSCROLL | WS_TABSTOP | WINDOW_STYLE((ES_MULTILINE | ES_WANTRETURN) as u32);
        let note = edit | WINDOW_STYLE(ES_AUTOVSCROLL as u32);
        let text = note | WS_HSCROLL | WINDOW_STYLE((ES_AUTOHSCROLL | ES_NOHIDESEL) as u32);
        let button = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        for (id, class, label, style) in [
            (NOTE, w!("EDIT"), w!(""), note),
            (APPS, w!("BUTTON"), w!("Name the programs that run"), button),
            (NOW, w!("BUTTON"), w!("Make it now"), button),
            (LATER, w!("BUTTON"), w!("In 10 seconds"), button),
            (TEXT, w!("EDIT"), w!(""), text),
            (SAVE, w!("BUTTON"), w!("Save…"), button),
            (COPY, w!("BUTTON"), w!("Copy"), button),
            (BACK, w!("BUTTON"), w!("Back"), button),
        ] {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                label,
                WS_CHILD | style,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(inst.into()),
                None,
            )?;
            if matches!(id, NOTE | TEXT) {
                SendMessageW(c, EM_SETLIMITTEXT, Some(WPARAM(4 << 20)), None);
                if theme.dark {
                    let _ = SetWindowTheme(c, w!("DarkMode_Explorer"), None);
                }
            }
        }
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                theme,
                fonts: fonts(GetDpiForWindow(hwnd).max(96)),
                brushes: [
                    CreateSolidBrush(colorref(theme.bar_bg)),
                    CreateSolidBrush(colorref(box_color(&theme))),
                ],
                reading: false,
                hide_apps: false,
                done: String::new(),
            })
        });
        set_fonts(hwnd);
        turn(false);
        Ok(hwnd)
    }
}

fn item(id: usize) -> Option<HWND> {
    let h = window()?;
    unsafe { GetDlgItem(Some(h), id as i32) }.ok()
}

fn focus(id: usize) {
    if let Some(c) = item(id) {
        unsafe {
            let _ = SetFocus(Some(c));
        }
    }
}

fn set_fonts(hwnd: HWND) {
    let Some(f) = with(|s| s.fonts) else { return };
    for id in ASK.into_iter().chain(READ) {
        unsafe {
            if let Ok(c) = GetDlgItem(Some(hwnd), id as i32) {
                let font = if id == TEXT { f[2] } else { f[0] };
                SendMessageW(
                    c,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
    }
}

/// Shows the first page or the finished report.
fn turn(reading: bool) {
    let Some(hwnd) = with(|s| {
        s.reading = reading;
        s.done.clear();
        s.hwnd
    }) else {
        return;
    };
    for (ids, on) in [(ASK, !reading), (READ, reading)] {
        for id in ids {
            if let Some(c) = item(id) {
                unsafe {
                    let _ = ShowWindow(c, if on { SW_SHOWNA } else { SW_HIDE });
                }
            }
        }
    }
    arrange(hwnd);
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

/// Where things are, in pixels.
struct Places {
    /// The text at the top and, on the first page, at the bottom.
    top: RECT,
    bottom: RECT,
    /// By control, for the page shown.
    controls: Vec<(usize, RECT)>,
}

fn places(w: i32, h: i32, dpi: i32, reading: bool) -> Places {
    let px = |d: i32| d * dpi / 96;
    let (pad, gap, button) = (px(16), px(8), px(32));
    let at = |x: i32, y: i32, w: i32, h: i32| RECT {
        left: x,
        top: y,
        right: x + w.max(0),
        bottom: y + h.max(0),
    };
    let wide = w - 2 * pad;
    let row = h - pad - button;
    let two = px(140);
    if reading {
        let top = at(pad, pad, wide, px(40));
        let box_top = top.bottom + gap;
        return Places {
            top,
            // What the buttons did, right of them.
            bottom: at(
                pad + 3 * (px(100) + gap) + gap,
                row,
                wide - 3 * (px(100) + gap) - gap,
                button,
            ),
            controls: vec![
                (TEXT, at(pad, box_top, wide, row - px(12) - box_top)),
                (SAVE, at(pad, row, px(100), button)),
                (COPY, at(pad + px(100) + gap, row, px(100), button)),
                (BACK, at(pad + 2 * (px(100) + gap), row, px(100), button)),
            ],
        };
    }
    let hint = at(pad, row - px(12) - px(60), wide, px(60));
    let apps = at(pad, hint.top - px(8) - px(28), px(320).min(wide), px(28));
    // The text about the report, then the question.
    let top = at(pad, pad, wide, px(44) + px(28));
    Places {
        top,
        bottom: hint,
        controls: vec![
            (
                NOTE,
                at(pad, top.bottom, wide, apps.top - px(12) - top.bottom),
            ),
            (APPS, apps),
            (NOW, at(pad, row, two, button)),
            (LATER, at(pad + two + gap, row, two, button)),
        ],
    }
}

fn places_of(hwnd: HWND) -> Option<Places> {
    let reading = with(|s| s.reading)?;
    let mut rc = RECT::default();
    let dpi = unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
        GetDpiForWindow(hwnd).max(96)
    };
    Some(places(rc.right, rc.bottom, dpi as i32, reading))
}

fn arrange(hwnd: HWND) {
    let Some(p) = places_of(hwnd) else { return };
    for (id, r) in p.controls {
        if let Some(c) = item(id) {
            unsafe {
                let _ = MoveWindow(c, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
            }
        }
    }
}

fn text_of(id: usize) -> String {
    let Some(c) = item(id) else {
        return String::new();
    };
    unsafe {
        let mut buf = vec![0u16; GetWindowTextLengthW(c) as usize + 1];
        let n = GetWindowTextW(c, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n]).replace("\r\n", "\n")
    }
}

/// Makes the report and shows it.
fn look() {
    let Some(hide_apps) = with(|s| s.hide_apps) else {
        return;
    };
    let report = super::build(&super::Options {
        note: text_of(NOTE),
        hide_apps,
    });
    turn(true);
    if let Some(c) = item(TEXT) {
        unsafe {
            let _ = SetWindowTextW(c, &HSTRING::from(report.replace('\n', "\r\n")));
            SendMessageW(c, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
        }
    }
    focus(TEXT);
}

/// Goes out of the way and looks in a moment.
fn look_later() {
    let Some(hwnd) = window() else { return };
    crate::settings::close();
    crate::trail::panel(hwnd, false);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        SetTimer(Some(hwnd), TIMER_LOOK, DELAY_MS, None);
    }
}

fn say(text: String) {
    if let Some(hwnd) = with(|s| {
        s.done = text;
        s.hwnd
    }) {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }
}

fn save() {
    let Some(hwnd) = window() else { return };
    let to = crate::settings::save_as(hwnd, &[("Text", "*.txt")], "txt", "beckon-report.txt");
    // The dialog ran its own message loop.
    let (Some(path), true) = (to, window().is_some()) else {
        return;
    };
    say(match super::save(&path, &text_of(TEXT)) {
        Ok(()) => format!(
            "Saved {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ),
        Err(e) => e,
    });
}

fn command(id: usize) {
    match id {
        APPS => {
            with(|s| s.hide_apps = !s.hide_apps);
            if let Some(c) = item(APPS) {
                unsafe {
                    let _ = InvalidateRect(Some(c), None, true);
                }
            }
        }
        NOW => look(),
        LATER => look_later(),
        SAVE => save(),
        COPY => {
            crate::textbox::set_clipboard(&text_of(TEXT).replace('\n', "\r\n"));
            say("Copied".into());
        }
        BACK => {
            turn(false);
            focus(NOTE);
        }
        _ => {}
    }
}

fn draw_text(hdc: HDC, text: &str, mut r: RECT, how: DRAW_TEXT_FORMAT) {
    // DrawTextW reads the first unit even when the length is 0, and an empty
    // Vec points nowhere.
    if text.is_empty() {
        return;
    }
    let mut t: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        DrawTextW(hdc, &mut t, &mut r, how | DT_NOPREFIX);
    }
}

fn draw_button(st: &State, d: &DRAWITEMSTRUCT) {
    let t = &st.theme;
    let id = d.CtlID as usize;
    let hdc = d.hDC;
    let main = matches!(id, NOW | SAVE);
    let down = d.itemState.0 & ODS_SELECTED.0 != 0;
    let label = crate::util::window_text(d.hwndItem);
    unsafe {
        let fill = |r: &RECT, c: Rgba| {
            let b = CreateSolidBrush(colorref(c));
            FillRect(hdc, r, b);
            let _ = DeleteObject(b.into());
        };
        let frame = |r: &RECT, c: Rgba| {
            let b = CreateSolidBrush(colorref(c));
            FrameRect(hdc, r, b);
            let _ = DeleteObject(b.into());
        };
        let old = SelectObject(hdc, st.fonts[0].into());
        SetBkMode(hdc, TRANSPARENT);
        let mut r = d.rcItem;
        fill(&r, t.bar_bg);
        if id == APPS {
            let side = (r.bottom - r.top) * 4 / 7;
            let y = r.top + (r.bottom - r.top - side) / 2;
            let tick = RECT {
                left: r.left + 1,
                top: y,
                right: r.left + 1 + side,
                bottom: y + side,
            };
            frame(&tick, t.text_dim);
            if !st.hide_apps {
                let k = (side / 4).max(2);
                fill(
                    &RECT {
                        left: tick.left + k,
                        top: tick.top + k,
                        right: tick.right - k,
                        bottom: tick.bottom - k,
                    },
                    t.accent,
                );
            }
            r.left = tick.right + side / 2;
            SetTextColor(hdc, colorref(t.text));
            draw_text(hdc, &label, r, DT_SINGLELINE | DT_VCENTER | DT_LEFT);
        } else {
            let face = mix(t.bar_bg, t.text, if down { 0.18 } else { 0.1 });
            fill(&r, face);
            if main {
                frame(&r, t.accent);
            }
            SetTextColor(hdc, colorref(t.text));
            draw_text(hdc, &label, r, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        }
        if d.itemState.0 & ODS_FOCUS.0 != 0 {
            SetTextColor(hdc, colorref(t.text));
            SetBkColor(hdc, colorref(t.bar_bg));
            let mut f = d.rcItem;
            let _ = InflateRect(&mut f, -2, -2);
            let _ = DrawFocusRect(hdc, &f);
        }
        SelectObject(hdc, old);
    }
}

fn paint(hwnd: HWND, hdc: HDC) {
    let Some(p) = places_of(hwnd) else { return };
    with(|st| unsafe {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        FillRect(hdc, &rc, st.brushes[0]);
        let old = SelectObject(hdc, st.fonts[0].into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, colorref(st.theme.text));
        if st.reading {
            draw_text(hdc, READ_HINT, p.top, DT_WORDBREAK);
            SetTextColor(hdc, colorref(st.theme.text_dim));
            draw_text(
                hdc,
                &st.done,
                p.bottom,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
        } else {
            draw_text(hdc, ABOUT, p.top, DT_WORDBREAK);
            SelectObject(hdc, st.fonts[1].into());
            let mut line = p.top;
            line.top = line.bottom - (line.bottom - line.top) * 28 / 72;
            draw_text(hdc, NOTE_HINT, line, DT_SINGLELINE | DT_VCENTER);
            SelectObject(hdc, st.fonts[0].into());
            SetTextColor(hdc, colorref(st.theme.text_dim));
            draw_text(hdc, DELAY_HINT, p.bottom, DT_WORDBREAK);
        }
        SelectObject(hdc, old);
    });
}

fn forget(st: State) {
    unsafe {
        for f in st.fonts {
            let _ = DeleteObject(f.into());
        }
        for b in st.brushes {
            let _ = DeleteObject(b.into());
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let (id, code) = (wparam.0 & 0xFFFF, (wparam.0 >> 16) as u32);
            if id == IDCANCEL.0 as usize {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            } else if code == BN_CLICKED && lparam.0 != 0 {
                command(id);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_LOOK => {
            let _ = KillTimer(Some(hwnd), TIMER_LOOK);
            look();
            crate::trail::panel(hwnd, true);
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::winlist::activate(hwnd);
            focus(TEXT);
            LRESULT(0)
        }
        WM_DRAWITEM => {
            let d = &*(lparam.0 as *const DRAWITEMSTRUCT);
            with(|st| draw_button(st, d));
            LRESULT(1)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut _);
            with(|st| {
                SetTextColor(hdc, colorref(st.theme.text));
                SetBkColor(hdc, colorref(box_color(&st.theme)));
                LRESULT(st.brushes[1].0 as isize)
            })
            .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        }
        WM_SIZE => {
            arrange(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, true);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let m = &mut *(lparam.0 as *mut MINMAXINFO);
            m.ptMinTrackSize = POINT {
                x: 480 * dpi / 96,
                y: 400 * dpi / 96,
            };
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new = fonts((wparam.0 & 0xFFFF) as u32);
            let old = with(|s| std::mem::replace(&mut s.fonts, new));
            set_fonts(hwnd);
            for f in old.into_iter().flatten() {
                let _ = DeleteObject(f.into());
            }
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            crate::trail::panel(hwnd, false);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(st) = STATE.with(|s| s.borrow_mut().take()) {
                forget(st);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Tab, Esc and Ctrl+A in the window. Call from the message loop before
/// dispatching; true when handled.
pub fn pre_translate(msg: &MSG) -> bool {
    if !(WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message) {
        return false;
    }
    let Some(hwnd) = window() else { return false };
    unsafe {
        if msg.hwnd != hwnd && !IsChild(hwnd, msg.hwnd).as_bool() {
            return false;
        }
        let id = GetDlgCtrlID(msg.hwnd) as usize;
        if msg.message == WM_KEYDOWN
            && msg.wParam.0 == VK_A.0 as usize
            && GetKeyState(VK_CONTROL.0 as i32) < 0
            && matches!(id, NOTE | TEXT)
        {
            SendMessageW(msg.hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            return true;
        }
        if msg.message == WM_KEYDOWN && GetKeyState(VK_CONTROL.0 as i32) >= 0 {
            // The text boxes keep Tab from the dialog keys.
            if msg.wParam.0 == VK_TAB.0 as usize {
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                if let Ok(next) = GetNextDlgTabItem(hwnd, Some(msg.hwnd), back) {
                    let _ = SetFocus(Some(next));
                }
                return true;
            }
            // Owner-drawn buttons don't take Enter by themselves.
            if msg.wParam.0 == VK_RETURN.0 as usize && !matches!(id, 0 | NOTE | TEXT) {
                // Not again while the key is held.
                if msg.lParam.0 & (1 << 30) == 0 {
                    command(id);
                }
                return true;
            }
        }
        IsDialogMessageW(hwnd, msg).as_bool()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_overlaps_at_the_smallest_size() {
        for (reading, dpi) in [(false, 96), (true, 96), (false, 192), (true, 192)] {
            let (w, h) = (464 * dpi / 96, 361 * dpi / 96);
            let p = places(w, h, dpi, reading);
            let mut all: Vec<RECT> = p.controls.iter().map(|c| c.1).collect();
            all.extend([p.top, p.bottom]);
            for (i, a) in all.iter().enumerate() {
                assert!(a.right > a.left && a.bottom > a.top, "{a:?}");
                assert!(
                    a.left >= 0 && a.right <= w && a.top >= 0 && a.bottom <= h,
                    "{a:?}"
                );
                for b in &all[i + 1..] {
                    let apart = a.right <= b.left
                        || b.right <= a.left
                        || a.bottom <= b.top
                        || b.bottom <= a.top;
                    assert!(apart, "{a:?} and {b:?}");
                }
            }
        }
    }

    /// Shows both pages for a while, to look at them (under Wine: with a
    /// screenshot of the X display).
    #[test]
    #[ignore]
    fn show_the_window() {
        let run = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < until {
                let mut m = MSG::default();
                unsafe {
                    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                        if !pre_translate(&m) {
                            let _ = TranslateMessage(&m);
                            DispatchMessageW(&m);
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        // The control with the focus after `key`.
        let press = |key: VIRTUAL_KEY| unsafe {
            let _ = PostMessageW(
                Some(GetFocus()),
                WM_KEYDOWN,
                WPARAM(key.0 as usize),
                LPARAM(1),
            );
            run(50);
            GetDlgCtrlID(GetFocus()) as usize
        };
        open();
        run(3000);
        focus(NOTE);
        assert_eq!([(); 4].map(|_| press(VK_TAB)), [APPS, NOW, LATER, NOTE]);
        assert_eq!(text_of(NOTE), "");
        turn(true);
        // Painted once with nothing to say about the buttons yet.
        run(300);
        focus(TEXT);
        assert_eq!([(); 4].map(|_| press(VK_TAB)), [SAVE, COPY, BACK, TEXT]);
        // Enter presses the button that has the focus.
        focus(BACK);
        press(VK_RETURN);
        assert_eq!(with(|s| s.reading), Some(false));
        turn(true);
        let c = item(TEXT).unwrap();
        let text = super::super::from_outside(true).replace('\n', "\r\n");
        unsafe {
            let _ = SetWindowTextW(c, &HSTRING::from(text));
        }
        say("Copied".into());
        assert!(text_of(TEXT).starts_with("Beckon problem report\nMade "));
        run(3000);
        unsafe {
            SendMessageW(window().unwrap(), WM_CLOSE, None, None);
        }
        assert!(window().is_none());
    }
}
