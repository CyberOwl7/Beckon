//! Keys, clipboard, mouse and drawing for Beckon's text boxes (the start menu
//! and cursor menu search, renaming a pin, and the text fields in Settings).
//! The editing itself is in `textfield`.
//!
//! Every box behaves like a standard Windows edit box: Ctrl+A, Ctrl+C/X/V
//! (and Ctrl/Shift+Insert, Shift+Delete), Ctrl+Z and Ctrl+Y / Ctrl+Shift+Z,
//! Left/Right/Home/End with Ctrl for words and Shift to select, Backspace and
//! Delete (Ctrl: a word), and the mouse: click, drag and double-click.

use std::cell::Cell;

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::render::{Painter, RectF, Rgba};
pub use crate::textfield::TextField;
use crate::textfield::View;

const CF_UNICODETEXT: u32 = 13;

thread_local! {
    /// A UTF-16 high surrogate from WM_CHAR, waiting for its pair (emoji and the like).
    static HIGH: Cell<u16> = const { Cell::new(0) };
    /// Last click: time, x, and whether it already was a double-click.
    static LAST_CLICK: Cell<(u32, f32)> = const { Cell::new((0, f32::NAN)) };
}

fn held(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

/// Handles an editing key from WM_KEYDOWN. Returns None when the key isn't an
/// editing key (the caller keeps its own meaning for it), otherwise
/// Some(text changed). `arrows`: Left/Right/Home/End move the caret; pass
/// false where those keys mean something else right now (an empty search box
/// whose Left/Right move between tiles, for example).
pub fn key(f: &mut TextField, vk: VIRTUAL_KEY, arrows: bool) -> Option<bool> {
    let ctrl = held(VK_CONTROL);
    let shift = held(VK_SHIFT);
    let alt = held(VK_MENU);
    if alt {
        return None;
    }
    let changed = match vk {
        VK_A if ctrl => {
            f.select_all();
            false
        }
        VK_C if ctrl => {
            copy(f);
            false
        }
        VK_INSERT if ctrl && !shift => {
            copy(f);
            false
        }
        VK_X if ctrl => {
            copy(f);
            f.delete_selection()
        }
        VK_DELETE if shift && !ctrl => {
            copy(f);
            f.delete_selection()
        }
        VK_V if ctrl => paste(f),
        VK_INSERT if shift && !ctrl => paste(f),
        VK_Z if ctrl && shift => f.redo(),
        VK_Z if ctrl => f.undo(),
        VK_Y if ctrl => f.redo(),
        VK_BACK => f.backspace(ctrl),
        VK_DELETE => f.delete(ctrl),
        VK_LEFT if arrows => {
            f.left(ctrl, shift);
            false
        }
        VK_RIGHT if arrows => {
            f.right(ctrl, shift);
            false
        }
        VK_HOME if arrows => {
            f.home(shift);
            false
        }
        VK_END if arrows => {
            f.end(shift);
            false
        }
        _ => return None,
    };
    Some(changed)
}

/// Types a WM_CHAR character. Control characters (Backspace, Ctrl+letters)
/// are left to `key`. Returns whether the text changed.
pub fn char_in(f: &mut TextField, unit: u32) -> bool {
    let unit = unit as u16;
    if (0xD800..0xDC00).contains(&unit) {
        HIGH.with(|h| h.set(unit));
        return false;
    }
    let c = if (0xDC00..0xE000).contains(&unit) {
        let hi = HIGH.with(|h| h.replace(0));
        char::decode_utf16([hi, unit]).next().and_then(|r| r.ok())
    } else {
        char::from_u32(unit as u32)
    };
    match c {
        Some(c) if !c.is_control() => f.type_char(c),
        _ => false,
    }
}

/// Copies the selection (nothing selected: nothing copied, like Windows).
pub fn copy(f: &TextField) {
    if f.has_selection() {
        set_clipboard(f.selected_text());
    }
}

fn paste(f: &mut TextField) -> bool {
    match get_clipboard() {
        Some(s) => f.insert(&s),
        None => false,
    }
}

pub fn get_clipboard() -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return None;
        }
        OpenClipboard(None).ok()?;
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

pub fn set_clipboard(s: &str) {
    let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(g) as *mut u16;
            let mut taken = false;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(g);
                // The clipboard owns the memory once this succeeds.
                taken = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(g.0))).is_ok();
            }
            if !taken {
                let _ = windows::Win32::Foundation::GlobalFree(Some(g));
            }
        }
        let _ = CloseClipboard();
    }
}

fn measure(s: &str, size: f32, weight: u32) -> f32 {
    crate::render::gfx()
        .and_then(|g| g.text_format(size, weight, false).map(|f| g.measure(s, &f)))
        .unwrap_or(0.0)
}

/// The char boundary nearest to window x (DIPs).
fn index_at(f: &TextField, x: f32) -> usize {
    let v = f.view.get();
    let target = x - v.x + v.scroll;
    if target <= 0.0 {
        return 0;
    }
    let s = f.as_str();
    let mut prev_w = 0.0;
    for (i, c) in s.char_indices() {
        let end = i + c.len_utf8();
        let w = measure(&s[..end], v.size, v.weight);
        if target < (prev_w + w) / 2.0 {
            return i;
        }
        prev_w = w;
    }
    s.len()
}

/// True when window point (x, y) is on the box as last drawn.
pub fn contains(f: &TextField, x: f32, y: f32) -> bool {
    let v = f.view.get();
    v.w > 0.0 && x >= v.x - 8.0 && x <= v.x + v.w + 8.0 && y >= v.y && y <= v.y + v.h
}

/// A left click at window x: places the caret (Shift: extends the selection;
/// a second click on the same spot soon after selects the word).
pub fn mouse_down(f: &mut TextField, x: f32) {
    let i = index_at(f, x);
    let now = unsafe { windows::Win32::UI::WindowsAndMessaging::GetMessageTime() } as u32;
    let dbl = unsafe { GetDoubleClickTime() };
    let (t, lx) = LAST_CLICK.with(|c| c.get());
    if now.wrapping_sub(t) <= dbl && (x - lx).abs() < 4.0 {
        let (a, b) = f.word_at(i);
        f.select(a, b);
        LAST_CLICK.with(|c| c.set((0, f32::NAN)));
        return;
    }
    LAST_CLICK.with(|c| c.set((now, x)));
    f.move_to(i, held(VK_SHIFT));
}

/// The mouse moved with the button down after `mouse_down`: extends the selection.
pub fn mouse_drag(f: &mut TextField, x: f32) {
    let i = index_at(f, x);
    f.move_to(i, true);
}

/// Colors for `draw`.
pub struct Style {
    pub size: f32,
    pub weight: u32,
    pub text: Rgba,
    pub selection: Rgba,
    /// None hides the caret (blink off, or the box isn't focused).
    pub caret: Option<Rgba>,
}

/// Draws the text with its selection and caret in `r` (the caret and
/// selection span the middle of `r`), scrolling so the caret stays in view.
pub fn draw(p: &Painter, f: &TextField, r: RectF, st: &Style) {
    let s = f.as_str();
    let caret_x = p.measure(&s[..f.caret()], st.size, st.weight);
    let total = p.measure(s, st.size, st.weight);
    let mut v = f.view.get();
    let mut scroll = if v.w == r.w { v.scroll } else { 0.0 };
    let room = (r.w - 2.0).max(1.0);
    if caret_x - scroll > room {
        scroll = caret_x - room;
    }
    if caret_x < scroll {
        scroll = caret_x;
    }
    scroll = scroll.min((total - room).max(0.0)).max(0.0);
    v = View {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
        scroll,
        size: st.size,
        weight: st.weight,
    };
    f.view.set(v);

    let line_h = (st.size * 1.45).min(r.h);
    let ly = r.y + (r.h - line_h) / 2.0;
    p.push_clip(RectF::new(r.x - 1.0, r.y, r.w + 3.0, r.h));
    if f.has_selection() {
        let (a, b) = f.selection();
        let xa = p.measure(&s[..a], st.size, st.weight);
        let xb = p.measure(&s[..b], st.size, st.weight);
        p.fill_round_rect(
            RectF::new(r.x + xa - scroll, ly, (xb - xa).max(2.0), line_h),
            2.0,
            st.selection,
        );
    }
    p.text(
        s,
        RectF::new(r.x - scroll, r.y, total + 20.0, r.h),
        st.size,
        st.weight,
        false,
        st.text,
    );
    if let Some(c) = st.caret {
        p.fill_round_rect(RectF::new(r.x + caret_x - scroll, ly, 1.5, line_h), 0.0, c);
    }
    p.pop_clip();
}

/// The selection color for `accent`: the accent, see-through enough for text on top.
pub fn selection_color(accent: Rgba) -> Rgba {
    Rgba(accent.0, accent.1, accent.2, 0.45)
}
