//! Beckon's message box: a text with OK, or a question with Yes and No. Works
//! like Windows' own, which is always white, but follows Beckon's theme.

use std::cell::Cell;

use windows::core::{w, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DWMWA_CLOAK;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_EDITCONTROL, SS_NOPREFIX};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::Rgba;
use crate::theme::Theme;
use crate::util::{colorref, draw_text, font};

const CLASS: PCWSTR = w!("Beckon.Message");
/// The text control. The buttons have the IDs of their answers.
const TEXT: i32 = 100;
const OK: i32 = IDOK.0;
const YES: i32 = IDYES.0;
const NO: i32 = IDNO.0;
/// How the text is broken into lines, measured and drawn alike.
const BREAKS: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Info,
    Warning,
    /// Yes or No. As in Windows, neither Esc nor the X answers it: "No" can
    /// be the answer that does something.
    Question,
    /// The same, with No chosen at first.
    CarefulQuestion,
}

impl Kind {
    fn asks(self) -> bool {
        matches!(self, Kind::Question | Kind::CarefulQuestion)
    }

    fn buttons(self) -> &'static [(i32, &'static str)] {
        if self.asks() {
            &[(YES, "Yes"), (NO, "No")]
        } else {
            &[(OK, "OK")]
        }
    }

    fn first(self) -> i32 {
        match self {
            Kind::Question => YES,
            Kind::CarefulQuestion => NO,
            _ => OK,
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Kind::Info => "\u{E946}",
            Kind::Warning => "\u{E7BA}",
            _ => "\u{E897}",
        }
    }

    /// Windows' own box, should this one not open.
    fn style(self) -> MESSAGEBOX_STYLE {
        match self {
            Kind::Info => MB_OK | MB_ICONINFORMATION,
            Kind::Warning => MB_OK | MB_ICONWARNING,
            Kind::Question => MB_YESNO | MB_ICONQUESTION,
            Kind::CarefulQuestion => MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
        }
    }
}

/// What the window needs while it is open; `show` owns it.
struct Dialog {
    kind: Kind,
    text: String,
    theme: Theme,
    /// Of the text, 1.0 = 100%.
    text_scale: f32,
    back: HBRUSH,
    /// Text and icon.
    fonts: Cell<[HFONT; 2]>,
    icon: Cell<RECT>,
    /// The button with the focus, for when the window gets it back.
    focus: Cell<i32>,
    answer: Cell<Option<i32>>,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.back.into());
        }
        delete(self.fonts.get());
    }
}

fn delete(fonts: [HFONT; 2]) {
    for f in fonts.into_iter().filter(|f| !f.is_invalid()) {
        unsafe {
            let _ = DeleteObject(f.into());
        }
    }
}

/// Shows the message and waits for the answer. True for Yes.
pub fn show(title: &str, text: &str, kind: Kind) -> bool {
    // Not `Config::load`: that writes a new file where there is none, as
    // before an install and after an uninstall.
    let cfg: crate::config::Config = std::fs::read_to_string(crate::paths::config_file())
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default();
    let theme = Theme::current(cfg.bar.theme, false);
    let dialog = Dialog {
        kind,
        text: text.into(),
        theme,
        text_scale: (cfg.general.text_scale as f32 / 100.0).clamp(0.8, 1.5),
        back: unsafe { CreateSolidBrush(colorref(theme.bar_bg)) },
        fonts: Cell::default(),
        icon: Cell::default(),
        focus: Cell::new(kind.first()),
        answer: Cell::new(None),
    };
    match create(title, &dialog) {
        Ok(hwnd) => wait(hwnd, &dialog) == YES,
        Err(e) => {
            tracing::error!("could not open the message window: {e}");
            let (title, text) = (HSTRING::from(title), HSTRING::from(text));
            let style = kind.style() | MB_SETFOREGROUND;
            unsafe { MessageBoxW(None, &text, &title, style) == IDYES }
        }
    }
}

fn create(title: &str, dialog: &Dialog) -> windows::core::Result<HWND> {
    let kind = dialog.kind;
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            style: if kind.asks() {
                CS_NOCLOSE
            } else {
                Default::default()
            },
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: if kind.asks() {
                w!("Beckon.Question")
            } else {
                CLASS
            },
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(inst.into()), PCWSTR(1 as _)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let at = crate::util::pointer();
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            wc.lpszClassName,
            &HSTRING::from(title),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            at.x,
            at.y,
            0,
            0,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        crate::panel::dark_frame(hwnd, dialog.theme.dark);
        let child = |class: PCWSTR, label: &str, style: WINDOW_STYLE, id: i32| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(label),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(id as isize as *mut _)),
                Some(inst.into()),
                None,
            )
        };
        let text = WINDOW_STYLE(SS_NOPREFIX.0 | SS_EDITCONTROL.0);
        let button = WS_TABSTOP | WINDOW_STYLE((BS_OWNERDRAW | BS_NOTIFY) as u32);
        let mut made = child(w!("STATIC"), &dialog.text, text, TEXT);
        for (id, label) in kind.buttons() {
            made = made.and_then(|_| child(w!("BUTTON"), label, button, *id));
        }
        if let Err(e) = made {
            let _ = DestroyWindow(hwnd);
            return Err(e);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, dialog as *const Dialog as isize);
        // Centered on the pointer's monitor.
        let (_, work, _) = crate::monitors::at(at);
        let (w, h) = arrange(hwnd, dialog);
        let _ = SetWindowPos(
            hwnd,
            None,
            work.left + (work.right - work.left - w) / 2,
            work.top + ((work.bottom - work.top - h) / 2).max(0),
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        Ok(hwnd)
    }
}

/// Runs the window until it is answered.
fn wait(hwnd: HWND, dialog: &Dialog) -> i32 {
    unsafe {
        let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(
            dialog.kind.style() & MB_ICONMASK,
        );
        // Windows shows a new window before it has painted, white inside. So
        // it stays cloaked until all of it is there.
        crate::panel::set(hwnd, DWMWA_CLOAK, BOOL::from(true));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let all = RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW;
        let _ = RedrawWindow(Some(hwnd), None, None, all);
        crate::panel::set(hwnd, DWMWA_CLOAK, BOOL::from(false));
        crate::winlist::activate(hwnd);
        focus(hwnd, dialog.focus.get());
        let mut m = MSG::default();
        while dialog.answer.get().is_none() {
            match GetMessageW(&mut m, None, 0, 0).0 {
                // Beckon is quitting: that is for the loop around this one.
                0 => {
                    PostQuitMessage(m.wParam.0 as i32);
                    break;
                }
                -1 => break,
                _ => {}
            }
            if !key(hwnd, dialog, &m) && !IsDialogMessageW(hwnd, &m).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
    }
    dialog.answer.get().unwrap_or(NO)
}

/// Enter, Y, N and Ctrl+C. The rest is as in any dialog.
fn key(hwnd: HWND, dialog: &Dialog, m: &MSG) -> bool {
    let ours = m.hwnd == hwnd || unsafe { IsChild(hwnd, m.hwnd) }.as_bool();
    // Not again while a key is held.
    if !ours || m.message != WM_KEYDOWN || m.lParam.0 & (1 << 30) != 0 {
        return false;
    }
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    match VIRTUAL_KEY(m.wParam.0 as u16) {
        VK_C if ctrl => {
            crate::textbox::set_clipboard(&dialog.text.replace('\n', "\r\n"));
        }
        VK_RETURN => dialog.answer.set(Some(dialog.focus.get())),
        VK_Y if dialog.kind.asks() && !ctrl => dialog.answer.set(Some(YES)),
        VK_N if dialog.kind.asks() && !ctrl => dialog.answer.set(Some(NO)),
        _ => return false,
    }
    true
}

fn focus(hwnd: HWND, id: i32) {
    unsafe {
        if let Ok(c) = GetDlgItem(Some(hwnd), id) {
            let _ = SetFocus(Some(c));
        }
    }
}

/// Where things are in the window, in pixels.
#[derive(Debug, PartialEq)]
struct Places {
    size: (i32, i32),
    icon: RECT,
    text: RECT,
    /// From left to right, against the right edge.
    buttons: Vec<RECT>,
}

const TEXT_W: i32 = 420;

/// `text`: how large it is, at most `TEXT_W` wide.
fn places(text: (i32, i32), buttons: i32, dpi: i32, scale: f32) -> Places {
    let px = |d: i32| d * dpi / 96;
    let (pad, icon, gap) = (px(20), px(28), px(8));
    let (bw, bh) = (px(96), (px(32) as f32 * scale.max(1.0)) as i32);
    let at = |x: i32, y: i32, w: i32, h: i32| RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let left = pad + icon + px(16);
    let tall = text.1.max(icon);
    let w = (left + text.0 + pad).max(px(320));
    let row = pad + tall + px(24);
    Places {
        size: (w, row + bh + px(16)),
        icon: at(pad, pad, icon, icon),
        // One line sits beside the middle of the icon.
        text: at(left, pad + (tall - text.1) / 2, text.0, text.1),
        buttons: (0..buttons)
            .map(|i| at(w - pad - (buttons - i) * (bw + gap) + gap, row, bw, bh))
            .collect(),
    }
}

/// Fonts and places for the monitor the window is on. Returns the window's size.
fn arrange(hwnd: HWND, dialog: &Dialog) -> (i32, i32) {
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let of = |dips: f32| (dips * dpi as f32 / 96.0).round() as i32;
        let new = [
            font(of(14.0 * dialog.text_scale), FW_NORMAL, w!("Segoe UI")),
            font(of(24.0), FW_NORMAL, w!("Segoe Fluent Icons")),
        ];
        let old = dialog.fonts.replace(new);
        let mut r = RECT {
            right: of(TEXT_W as f32),
            ..Default::default()
        };
        let hdc = GetDC(Some(hwnd));
        let before = SelectObject(hdc, new[0].into());
        let mut t: Vec<u16> = dialog.text.encode_utf16().chain([0]).collect();
        let n = t.len() - 1;
        DrawTextW(hdc, &mut t[..n], &mut r, BREAKS | DT_NOPREFIX | DT_CALCRECT);
        SelectObject(hdc, before);
        ReleaseDC(Some(hwnd), hdc);

        let buttons = dialog.kind.buttons();
        // A little wider than measured, so that the control breaks the same lines.
        let size = (r.right + of(2.0), r.bottom);
        let p = places(size, buttons.len() as i32, dpi, dialog.text_scale);
        dialog.icon.set(p.icon);
        let ids = [TEXT].into_iter().chain(buttons.iter().map(|b| b.0));
        for (id, r) in ids.zip([p.text].into_iter().chain(p.buttons)) {
            if let Ok(c) = GetDlgItem(Some(hwnd), id) {
                let font = WPARAM(new[0].0 as usize);
                SendMessageW(c, WM_SETFONT, Some(font), Some(LPARAM(1)));
                let _ = MoveWindow(c, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
            }
        }
        delete(old);
        let mut outer = RECT {
            right: p.size.0,
            bottom: p.size.1,
            ..Default::default()
        };
        let _ = windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(
            &mut outer,
            WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32),
            false,
            WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32),
            dpi as u32,
        );
        (outer.right - outer.left, outer.bottom - outer.top)
    }
}

fn fill(hdc: HDC, r: &RECT, c: Rgba) {
    unsafe {
        let b = CreateSolidBrush(colorref(c));
        FillRect(hdc, r, b);
        let _ = DeleteObject(b.into());
    }
}

fn draw_button(dialog: &Dialog, d: &DRAWITEMSTRUCT) {
    let t = &dialog.theme;
    let has = |state: u32| d.itemState.0 & state != 0;
    let part = if has(ODS_SELECTED.0) { 0.18 } else { 0.1 };
    let mix = |a: f32, b: f32| a + (b - a) * part;
    let (a, b) = (t.bar_bg, t.text);
    let face = Rgba(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2), 1.0);
    unsafe {
        let mut r = d.rcItem;
        if has(ODS_FOCUS.0) {
            fill(d.hDC, &r, t.accent);
            let line = -(GetDpiForWindow(d.hwndItem).max(96) as i32 * 3 / 2 / 96);
            let _ = InflateRect(&mut r, line, line);
        }
        fill(d.hDC, &r, face);
        let old = SelectObject(d.hDC, dialog.fonts.get()[0].into());
        SetBkMode(d.hDC, TRANSPARENT);
        SetTextColor(d.hDC, colorref(t.text));
        let label = crate::util::window_text(d.hwndItem);
        let how = DT_SINGLELINE | DT_VCENTER | DT_CENTER;
        draw_text(d.hDC, &label, r, how);
        SelectObject(d.hDC, old);
    }
}

fn paint(dialog: &Dialog, hdc: HDC) {
    unsafe {
        let old = SelectObject(hdc, dialog.fonts.get()[1].into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, colorref(dialog.theme.accent));
        let how = DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOCLIP;
        draw_text(hdc, dialog.kind.glyph(), dialog.icon.get(), how);
        SelectObject(hdc, old);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(dialog) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog).as_ref() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        WM_COMMAND => {
            let (id, code) = ((wparam.0 & 0xFFFF) as i32, (wparam.0 >> 16) as u32);
            let button = lparam.0 != 0;
            if button && code == BN_CLICKED {
                dialog.answer.set(Some(id));
            } else if button && code == BN_SETFOCUS {
                dialog.focus.set(id);
            } else if !button && id == IDCANCEL.0 && !dialog.kind.asks() {
                dialog.answer.set(Some(OK));
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if !dialog.kind.asks() {
                dialog.answer.set(Some(OK));
            }
            LRESULT(0)
        }
        // Back from another window.
        WM_SETFOCUS => {
            focus(hwnd, dialog.focus.get());
            LRESULT(0)
        }
        WM_DRAWITEM => {
            draw_button(dialog, &*(lparam.0 as *const DRAWITEMSTRUCT));
            LRESULT(1)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as *mut _);
            SetTextColor(hdc, colorref(dialog.theme.text));
            SetBkColor(hdc, colorref(dialog.theme.bar_bg));
            LRESULT(dialog.back.0 as isize)
        }
        WM_DPICHANGED => {
            let (w, h) = arrange(hwnd, dialog);
            let r = &*(lparam.0 as *const RECT);
            let how = SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, None, r.left, r.top, w, h, how);
            let _ = InvalidateRect(Some(hwnd), None, true);
            LRESULT(0)
        }
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            FillRect(HDC(wparam.0 as *mut _), &rc, dialog.back);
            LRESULT(1)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(dialog, hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_fits_and_nothing_overlaps() {
        for text in [(60, 19), (420, 19), (420, 400)] {
            for (buttons, dpi) in [(1, 96), (2, 96), (2, 192)] {
                let text = (text.0 * dpi / 96, text.1 * dpi / 96);
                let p = places(text, buttons, dpi, 1.5);
                let mut all = vec![p.icon, p.text];
                all.extend(&p.buttons);
                assert_eq!(p.text.right - p.text.left, text.0);
                for (i, a) in all.iter().enumerate() {
                    assert!(a.left >= 0 && a.right <= p.size.0, "{p:?}");
                    assert!(a.top >= 0 && a.bottom <= p.size.1, "{p:?}");
                    for b in &all[i + 1..] {
                        let apart = a.right <= b.left || a.bottom <= b.top;
                        assert!(apart, "{a:?} and {b:?}");
                    }
                }
            }
        }
    }

    type Msgs = &'static [(u32, usize)];

    /// Opens each kind and answers it with real messages (under Wine: with
    /// time for a screenshot of the X display before each answer).
    #[test]
    #[ignore]
    fn show_the_boxes() {
        let answer = |class: PCWSTR, msgs: Msgs| {
            let class = class.0 as usize;
            std::thread::spawn(move || unsafe {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                let h = FindWindowW(PCWSTR(class as *const u16), None).unwrap();
                for (msg, w) in msgs {
                    crate::util::post(h, *msg, *w, 1);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            })
        };
        let long = "Start Beckon instead of Explorer every time you sign in?\n\n\
            Settings, Store apps & tray icons keep working.\n\n\
            Ways back: C:\\Users\\Somebody\\With\\A\\Very\\Long\\Folder\\Name\\That\\Does\\Not\\Fit\\In\\One\\Line\\restore-explorer-shell.cmd from Task Manager.";
        let question = w!("Beckon.Question");
        const ENTER: usize = VK_RETURN.0 as usize;
        const ESC: usize = VK_ESCAPE.0 as usize;
        const TAB: usize = VK_TAB.0 as usize;
        // Neither Esc nor closing answers a question.
        let cases: [(Kind, Msgs, bool); 5] = [
            (
                Kind::Question,
                &[(WM_KEYDOWN, ESC), (WM_CLOSE, 0), (WM_KEYDOWN, ENTER)],
                true,
            ),
            (Kind::CarefulQuestion, &[(WM_KEYDOWN, ENTER)], false),
            (Kind::CarefulQuestion, &[(WM_KEYDOWN, b'Y' as usize)], true),
            (
                Kind::Question,
                &[(WM_KEYDOWN, TAB), (WM_KEYDOWN, ENTER)],
                false,
            ),
            (Kind::Question, &[(WM_KEYDOWN, b'N' as usize)], false),
        ];
        for (kind, msgs, yes) in cases {
            let t = answer(question, msgs);
            assert_eq!(show("Beckon", long, kind), yes, "{kind:?} {msgs:?}");
            t.join().unwrap();
        }
        for msgs in [&[(WM_KEYDOWN, ESC)] as Msgs, &[(WM_CLOSE, 0)]] {
            let t = answer(CLASS, msgs);
            assert!(!show("Beckon", "Beckon has been removed.", Kind::Warning));
            t.join().unwrap();
        }
    }
}
