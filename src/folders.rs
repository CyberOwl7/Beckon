//! The list that opens from a folder or group pinned to the bar: its shortcuts
//! and files with icons. Subfolders open as a second list beside the first.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::pins::Pin;
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.FolderList";
const WM_MOUSELEAVE: u32 = 0x02A3;
const WIDTH: f32 = 300.0;
const TITLE_H: f32 = 40.0;
const ROW_H: f32 = 34.0;
const PAD: f32 = 6.0;
const MAX_ROWS: usize = 14;
const MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    target: String,
    is_dir: bool,
    /// For a subgroup: its items.
    items: Option<Vec<Pin>>,
}

struct Level {
    hwnd: HWND,
    surface: Option<Surface>,
    dpi: u32,
    size: (i32, i32),
    origin: POINT,
    title: String,
    /// Folder path the title opens (empty for a group).
    path: String,
    entries: Vec<Entry>,
    hover: Option<usize>,
    /// The entry whose sublist is open.
    open_child: Option<usize>,
    title_hover: bool,
    scroll: usize,
    tracking: bool,
}

thread_local! {
    static LEVELS: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
    static THEME: RefCell<Option<Theme>> = const { RefCell::new(None) };
    /// The bar pin whose list is open.
    static OPEN_PIN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub fn is_open() -> bool {
    LEVELS.with(|l| l.try_borrow().map(|l| !l.is_empty()).unwrap_or(true))
}

pub fn open_pin() -> Option<usize> {
    OPEN_PIN.with(|c| c.get()).filter(|_| is_open())
}

/// Opens the list for bar pin `index` (or closes it if it is open).
pub fn toggle(index: usize, pin: &Pin, anchor: POINT, above: bool, theme: Theme) {
    if open_pin() == Some(index) {
        close_all();
        return;
    }
    close_all();
    if register().is_err() {
        return;
    }
    THEME.with(|t| *t.borrow_mut() = Some(theme));
    OPEN_PIN.with(|c| c.set(Some(index)));
    let entries = if pin.group {
        group_entries(&pin.items)
    } else {
        list_dir(&pin.target)
    };
    let path = if pin.group {
        String::new()
    } else {
        pin.target.clone()
    };
    open_level(pin.name.clone(), path, entries, Place::Bar(anchor, above));
}

pub fn close_all() {
    let levels = LEVELS.with(|l| std::mem::take(&mut *l.borrow_mut()));
    OPEN_PIN.with(|c| c.set(None));
    for l in levels {
        unsafe {
            let _ = DestroyWindow(l.hwnd);
        }
    }
}

fn close_from(depth: usize) {
    let gone: Vec<Level> = LEVELS.with(|l| {
        let mut l = l.borrow_mut();
        if depth < l.len() {
            l.drain(depth..).collect()
        } else {
            Vec::new()
        }
    });
    for l in gone {
        unsafe {
            let _ = DestroyWindow(l.hwnd);
        }
    }
}

fn group_entries(items: &[Pin]) -> Vec<Entry> {
    items
        .iter()
        .map(|p| Entry {
            name: p.name.clone(),
            target: p.target.clone(),
            is_dir: p.is_folder(),
            items: p.group.then(|| p.items.clone()),
        })
        .collect()
}

/// A folder's entries: folders first, then files, A to Z; hidden and system files skipped.
fn list_dir(path: &str) -> Vec<Entry> {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    let Ok(rd) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if meta.file_attributes() & (HIDDEN | SYSTEM) != 0 {
                return None;
            }
            let full = e.path();
            let file = e.file_name().to_string_lossy().into_owned();
            let is_dir = meta.is_dir();
            let name = if is_dir {
                file
            } else {
                crate::pins::for_path(&full.to_string_lossy()).name
            };
            Some(Entry {
                name,
                target: full.to_string_lossy().into_owned(),
                is_dir,
                items: None,
            })
        })
        .take(MAX_ENTRIES)
        .collect();
    out.sort_by_key(|e| (!e.is_dir, e.name.to_lowercase()));
    out
}

enum Place {
    /// Above (or below) the bar, centered on the point.
    Bar(POINT, bool),
    /// Beside a row of the parent list: the row's screen rect.
    Beside(RECT),
}

fn register() -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let name = util::wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: util::pcwstr(&name),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        Ok(())
    }
}

fn open_level(title: String, path: String, entries: Vec<Entry>, place: Place) {
    let point = match place {
        Place::Bar(p, _) => p,
        Place::Beside(r) => POINT {
            x: r.right,
            y: r.top,
        },
    };
    let (work, dpi) = unsafe {
        let m = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(m, &mut mi);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcWork, dx.max(96))
    };
    let s = dpi as f32 / 96.0;
    let rows = entries.len().clamp(1, MAX_ROWS);
    let (wd, hd) = (WIDTH, TITLE_H + rows as f32 * ROW_H + 2.0 * PAD);
    let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
    let gap = (10.0 * s) as i32;
    let (x, y) = match place {
        Place::Bar(a, above) => (a.x - w / 2, if above { a.y - gap - h } else { a.y + gap }),
        Place::Beside(r) => {
            let x = if r.right + 4 + w <= work.right {
                r.right + 4
            } else {
                r.left - 4 - w
            };
            (x, r.top - (PAD * s) as i32)
        }
    };
    let x = x.clamp(work.left + 4, (work.right - w - 4).max(work.left));
    let y = y.clamp(work.top + 4, (work.bottom - h - 4).max(work.top));
    let depth = LEVELS.with(|l| l.borrow().len());
    // The first list takes focus (so a click elsewhere closes it); sublists don't,
    // so the first stays active.
    let ex = if depth == 0 {
        WINDOW_EX_STYLE(0)
    } else {
        WS_EX_NOACTIVATE
    };
    let hwnd = unsafe {
        CreateWindowExW(
            ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            &windows::core::HSTRING::from(CLASS),
            w!("Beckon"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        )
    };
    let Ok(hwnd) = hwnd else { return };
    unsafe {
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
    LEVELS.with(|l| {
        l.borrow_mut().push(Level {
            hwnd,
            surface: None,
            dpi,
            size: (w, h),
            origin: POINT { x, y },
            title,
            path,
            entries,
            hover: None,
            open_child: None,
            title_hover: false,
            scroll: 0,
            tracking: false,
        })
    });
    paint(hwnd);
    unsafe {
        let _ = ShowWindow(
            hwnd,
            if depth == 0 {
                SW_SHOW
            } else {
                SW_SHOWNOACTIVATE
            },
        );
    }
    if depth == 0 {
        crate::winlist::activate(hwnd);
    }
}

fn panel(theme: &Theme) -> Rgba {
    if theme.dark {
        Rgba::hex(0x2B2B2B, 1.0)
    } else {
        Rgba::hex(0xF9F9F9, 1.0)
    }
}

fn row_rect(i: usize, scroll: usize) -> RectF {
    RectF::new(
        PAD,
        TITLE_H + PAD + (i.saturating_sub(scroll)) as f32 * ROW_H,
        WIDTH - 2.0 * PAD,
        ROW_H,
    )
}

fn paint(hwnd: HWND) {
    let Some(theme) = THEME.with(|t| *t.borrow()) else {
        return;
    };
    LEVELS.with(|l| {
        let Ok(mut l) = l.try_borrow_mut() else {
            return;
        };
        let Some(lv) = l.iter_mut().find(|x| x.hwnd == hwnd) else {
            return;
        };
        let (w, h) = lv.size;
        // None yet, or made on a graphics device that has since been replaced.
        if !lv.surface.as_ref().is_some_and(|s| s.is_current()) {
            lv.surface = Surface::new(hwnd, w as u32, h as u32).ok();
        }
        let s = lv.dpi as f32 / 96.0;
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        let Some(surf) = lv.surface.as_ref() else {
            return;
        };
        surf.draw(lv.dpi as f32, |p| {
            let r = RectF::new(0.0, 0.0, wd, hd);
            p.fill_round_rect(r, 8.0, panel(&theme));
            p.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
            let tr = RectF::new(PAD, PAD, wd - 2.0 * PAD, TITLE_H - 4.0);
            if lv.title_hover && !lv.path.is_empty() {
                p.fill_round_rect(tr, 6.0, theme.hover);
            }
            p.glyph(
                if lv.path.is_empty() {
                    '\u{E8FD}'
                } else {
                    '\u{E8B7}'
                },
                RectF::new(tr.x + 6.0, tr.y, 24.0, tr.h),
                14.0,
                theme.text,
            );
            p.text(
                &lv.title,
                RectF::new(tr.x + 36.0, tr.y, tr.w - 70.0, tr.h),
                13.5,
                600,
                false,
                theme.text,
            );
            if !lv.path.is_empty() {
                p.glyph(
                    '\u{E8A7}',
                    RectF::new(tr.x + tr.w - 30.0, tr.y, 24.0, tr.h),
                    11.0,
                    theme.text_dim,
                );
            }
            p.fill_round_rect(
                RectF::new(PAD, TITLE_H + 1.0, wd - 2.0 * PAD, 1.0),
                0.0,
                theme.bar_border,
            );
            if lv.entries.is_empty() {
                p.text(
                    "Empty",
                    row_rect(0, 0).inset(12.0, 0.0),
                    13.0,
                    400,
                    false,
                    theme.text_dim,
                );
            }
            for (i, e) in lv.entries.iter().enumerate().skip(lv.scroll).take(MAX_ROWS) {
                let rr = row_rect(i, lv.scroll);
                if lv.hover == Some(i) || lv.open_child == Some(i) {
                    p.fill_round_rect(rr, 6.0, theme.hover);
                }
                let ir = RectF::new(rr.x + 10.0, rr.y + (rr.h - 20.0) / 2.0, 20.0, 20.0);
                let bmp =
                    if e.items.is_some() || e.target.is_empty() || crate::pins::is_url(&e.target) {
                        None
                    } else {
                        crate::icons::for_target(&e.target, true, p.px(ir.w))
                    };
                match bmp {
                    Some(b) => p.bitmap(&b, ir, 1.0),
                    None => p.glyph(
                        if e.is_dir { '\u{E8B7}' } else { '\u{E8A5}' },
                        ir,
                        15.0,
                        theme.text,
                    ),
                }
                p.text(
                    &e.name,
                    RectF::new(ir.x + 30.0, rr.y, rr.w - 70.0, rr.h),
                    13.0,
                    400,
                    false,
                    theme.text,
                );
                if e.is_dir {
                    p.glyph(
                        '\u{E76C}',
                        RectF::new(rr.x + rr.w - 28.0, rr.y, 20.0, rr.h),
                        10.0,
                        theme.text_dim,
                    );
                }
            }
            let n = lv.entries.len();
            if n > MAX_ROWS {
                // Scroll position.
                let track = hd - TITLE_H - 2.0 * PAD;
                let thumb = (track * MAX_ROWS as f32 / n as f32).max(16.0);
                let top =
                    TITLE_H + PAD + (track - thumb) * lv.scroll as f32 / (n - MAX_ROWS) as f32;
                p.fill_round_rect(
                    RectF::new(wd - 5.0, top, 3.0, thumb),
                    1.5,
                    theme.text_dim.with_alpha(0.5),
                );
            }
        });
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Title,
    Row(usize),
}

fn hit(hwnd: HWND, lparam: LPARAM) -> Option<(usize, Hit)> {
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let depth = l.iter().position(|v| v.hwnd == hwnd)?;
        let lv = &l[depth];
        let s = lv.dpi as f32 / 96.0;
        let y = y / s;
        if y < TITLE_H {
            return Some((depth, Hit::Title));
        }
        let i = lv.scroll + ((y - TITLE_H - PAD) / ROW_H).floor().max(0.0) as usize;
        (i < lv.entries.len() && i < lv.scroll + MAX_ROWS).then_some((depth, Hit::Row(i)))
    })
}

fn activate_row(depth: usize, i: usize) {
    let info = LEVELS.with(|l| {
        let l = l.borrow();
        let lv = l.get(depth)?;
        let e = lv.entries.get(i)?.clone();
        let rr = row_rect(i, lv.scroll);
        let s = lv.dpi as f32 / 96.0;
        let screen = RECT {
            left: lv.origin.x + (rr.x * s) as i32,
            top: lv.origin.y + (rr.y * s) as i32,
            right: lv.origin.x + ((rr.x + rr.w) * s) as i32,
            bottom: lv.origin.y + ((rr.y + rr.h) * s) as i32,
        };
        Some((e, screen, lv.hwnd))
    });
    let Some((e, screen, hwnd)) = info else {
        return;
    };
    if e.is_dir {
        close_from(depth + 1);
        let entries = match &e.items {
            Some(items) => group_entries(items),
            None => list_dir(&e.target),
        };
        let path = if e.items.is_some() {
            String::new()
        } else {
            e.target.clone()
        };
        LEVELS.with(|l| {
            if let Some(lv) = l.borrow_mut().get_mut(depth) {
                lv.open_child = Some(i);
            }
        });
        paint(hwnd);
        open_level(e.name, path, entries, Place::Beside(screen));
    } else {
        close_all();
        crate::apps::open(&e.target);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // Sublists never take focus, so the first list stays active.
            let depth = LEVELS.with(|l| l.borrow().iter().position(|v| v.hwnd == hwnd));
            if depth.is_some_and(|d| d > 0) {
                return LRESULT(MA_NOACTIVATE as isize);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        WM_CLOSE => {
            close_all();
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 as u16 == VK_ESCAPE.0 => {
            close_all();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            // The wheel goes to the focused (first) list; scroll the one under the pointer.
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let target = WindowFromPoint(pt);
            let changed = LEVELS.with(|l| {
                let mut l = l.borrow_mut();
                let lv = l.iter_mut().find(|v| v.hwnd == target)?;
                let max = lv.entries.len().saturating_sub(MAX_ROWS);
                let next = if delta > 0 {
                    lv.scroll.saturating_sub(3)
                } else {
                    (lv.scroll + 3).min(max)
                };
                (next != lv.scroll).then(|| {
                    lv.scroll = next;
                    lv.hwnd
                })
            });
            if let Some(h) = changed {
                close_from(
                    LEVELS.with(|l| l.borrow().iter().position(|v| v.hwnd == h).unwrap_or(0)) + 1,
                );
                LEVELS.with(|l| {
                    if let Some(lv) = l.borrow_mut().iter_mut().find(|v| v.hwnd == h) {
                        lv.open_child = None;
                    }
                });
                paint(h);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let h = hit(hwnd, lparam);
            let changed = LEVELS.with(|l| {
                let mut l = l.borrow_mut();
                let lv = l.iter_mut().find(|v| v.hwnd == hwnd)?;
                if !lv.tracking {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    lv.tracking = TrackMouseEvent(&mut tme).is_ok();
                }
                let row = match h {
                    Some((_, Hit::Row(i))) => Some(i),
                    _ => None,
                };
                let title = matches!(h, Some((_, Hit::Title)));
                let changed = lv.hover != row || lv.title_hover != title;
                lv.hover = row;
                lv.title_hover = title;
                Some(changed)
            });
            if changed == Some(true) {
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            LEVELS.with(|l| {
                if let Some(lv) = l.borrow_mut().iter_mut().find(|v| v.hwnd == hwnd) {
                    lv.hover = None;
                    lv.title_hover = false;
                    lv.tracking = false;
                }
            });
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            match hit(hwnd, lparam) {
                Some((depth, Hit::Row(i))) => activate_row(depth, i),
                Some((depth, Hit::Title)) => {
                    let path = LEVELS.with(|l| l.borrow().get(depth).map(|v| v.path.clone()));
                    if let Some(p) = path.filter(|p| !p.is_empty()) {
                        close_all();
                        crate::apps::open(&p);
                    }
                }
                None => {}
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
