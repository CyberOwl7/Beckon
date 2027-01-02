//! The list that opens from a folder or group pinned to the bar: its shortcuts
//! and files with icons. Subfolders open as a second list beside the first.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::pins::Pin;
use crate::render::{RectF, Rgba, Surface};
use crate::theme::Theme;
use crate::util;

const CLASS: &str = "Beckon.FolderList";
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

/// Posted to the main window when a folder that was slow to list has been
/// read (`listed`).
pub const WM_BECKON_FOLDER_LISTED: u32 = WM_APP + 75;

/// How long opening a list waits for the folder's contents before it opens
/// with "Loading…" and fills in when they arrive.
const LIST_WAIT: std::time::Duration = std::time::Duration::from_millis(120);

/// A folder's entries, or the channel they will arrive on.
enum Listing {
    Ready(Vec<Entry>),
    Late(std::sync::mpsc::Receiver<Vec<Entry>>),
}

/// Lists `path` on a helper thread: a folder on a network share or a
/// sleeping or unplugged drive can take seconds to answer, and this thread
/// also runs the mouse and keyboard hooks. A local folder answers well
/// within `LIST_WAIT` and opens exactly as before.
fn list_dir_soon(path: &str) -> Listing {
    let (tx, rx) = std::sync::mpsc::channel();
    let main = crate::app::main_hwnd().0 as isize;
    let spawned = std::thread::Builder::new()
        .name("beckon-folder-list".into())
        .spawn({
            let path = path.to_string();
            move || {
                // Fails when the list was closed meanwhile: nothing to tell.
                if tx.send(list_dir(&path)).is_ok() {
                    crate::util::post(
                        crate::util::isize_to_hwnd(main),
                        WM_BECKON_FOLDER_LISTED,
                        0,
                        0,
                    );
                }
            }
        });
    if spawned.is_err() {
        return Listing::Ready(list_dir(path));
    }
    match rx.recv_timeout(LIST_WAIT) {
        Ok(entries) => Listing::Ready(entries),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Listing::Late(rx),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Listing::Ready(Vec::new()),
    }
}

/// Height in pixels of a list with `entries` entries.
fn list_height(entries: usize, scale: f32) -> i32 {
    let rows = entries.clamp(1, MAX_ROWS);
    ((TITLE_H + rows as f32 * ROW_H + 2.0 * PAD) * scale).round() as i32
}

/// Keeps a list `h` tall inside the work area.
fn clamp_y(y: i32, h: i32, work: &RECT) -> i32 {
    crate::util::keep_inside(y, h, work.top, work.bottom, 4)
}

/// WM_BECKON_FOLDER_LISTED: fills in the open lists whose folders have now
/// been read, and resizes them to fit.
pub fn listed() {
    let filled: Vec<HWND> = LEVELS.with(|l| {
        let Ok(mut l) = l.try_borrow_mut() else {
            return Vec::new();
        };
        let mut filled = Vec::new();
        for lv in l.iter_mut() {
            let Some(entries) = lv.waiting.as_ref().and_then(|rx| rx.try_recv().ok()) else {
                continue;
            };
            lv.waiting = None;
            lv.entries = entries;
            let s = lv.dpi as f32 / 96.0;
            let h = list_height(lv.entries.len(), s);
            let (w, old_h) = lv.size;
            // A list above the bar keeps its bottom edge where it is.
            let y = if lv.grows_up {
                lv.origin.y + old_h - h
            } else {
                lv.origin.y
            };
            let y = clamp_y(y, h, &lv.work);
            lv.size = (w, h);
            lv.origin.y = y;
            lv.surface = None;
            unsafe {
                let _ = SetWindowPos(
                    lv.hwnd,
                    None,
                    lv.origin.x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            filled.push(lv.hwnd);
        }
        filled
    });
    for hwnd in filled {
        paint(hwnd);
    }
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
    /// The folder is still being read: its entries arrive here.
    waiting: Option<std::sync::mpsc::Receiver<Vec<Entry>>>,
    /// Opened above the bar: it grows upward when its entries arrive late.
    grows_up: bool,
    /// The work area of its monitor.
    work: RECT,
    hover: Option<usize>,
    /// The entry whose sublist is open.
    open_child: Option<usize>,
    title_hover: bool,
    /// The first row shown (part of one while the list glides).
    scroll: f32,
    coast: crate::anim::Coast,
    tracking: bool,
}

thread_local! {
    static LEVELS: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
    static THEME: RefCell<Option<Theme>> = const { RefCell::new(None) };
    /// The bar pin whose list is open.
    static OPEN_PIN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Icons read in the background have arrived: every open list repaints.
pub fn icons_ready() {
    let open: Vec<HWND> = LEVELS.with(|l| {
        l.try_borrow()
            .map(|l| l.iter().map(|x| x.hwnd).collect())
            .unwrap_or_default()
    });
    for hwnd in open {
        paint(hwnd);
    }
}

pub fn is_open() -> bool {
    LEVELS.with(|l| l.try_borrow().map_or(true, |l| !l.is_empty()))
}

/// The first list's window while one is open.
pub fn window() -> Option<HWND> {
    LEVELS.with(|l| l.try_borrow().ok()?.first().map(|l| l.hwnd))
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
    let _probe = crate::stats::probe("open folder list");
    if register().is_err() {
        return;
    }
    THEME.with(|t| *t.borrow_mut() = Some(theme));
    OPEN_PIN.with(|c| c.set(Some(index)));
    let entries = if pin.group {
        Listing::Ready(group_entries(&pin.items))
    } else {
        list_dir_soon(&pin.target)
    };
    let path = if pin.group {
        String::new()
    } else {
        pin.target.clone()
    };
    open_level(pin.name.clone(), path, entries, Place::Bar(anchor, above));
}

pub fn close_all() {
    OPEN_PIN.with(|c| c.set(None));
    close_from(0);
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
            crate::trail::panel(l.hwnd, false);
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
        .collect();
    // Sorted first, then cut: cutting first kept whichever 500 the disk
    // happened to list first, so a big folder showed a random part of itself.
    out.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    out.truncate(MAX_ENTRIES);
    out
}

enum Place {
    /// Above (or below) the bar, centered on the point.
    Bar(POINT, bool),
    /// Beside a row of the parent list: the row's screen rect.
    Beside(RECT),
}

fn register() -> windows::core::Result<()> {
    util::register_class(CLASS, Some(wndproc), Default::default())
}

fn open_level(title: String, path: String, listing: Listing, place: Place) {
    let (entries, waiting) = match listing {
        Listing::Ready(entries) => (entries, None),
        Listing::Late(rx) => (Vec::new(), Some(rx)),
    };
    let grows_up = matches!(place, Place::Bar(_, true));
    let point = match place {
        Place::Bar(p, _) => p,
        Place::Beside(r) => POINT {
            x: r.right,
            y: r.top,
        },
    };
    let (_, work, dpi) = crate::monitors::at(point);
    let s = dpi as f32 / 96.0;
    let (w, h) = ((WIDTH * s).round() as i32, list_height(entries.len(), s));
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
    let x = crate::util::keep_inside(x, w, work.left, work.right, 4);
    let y = clamp_y(y, h, &work);
    let depth = LEVELS.with(|l| l.borrow().len());
    // The first list takes focus (so a click elsewhere closes it); sublists don't,
    // so the first stays active.
    let window = crate::panel::list_window(CLASS, depth == 0, POINT { x, y }, (w, h));
    let Some(hwnd) = window else { return };
    crate::panel::round(hwnd);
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
            waiting,
            grows_up,
            work,
            hover: None,
            open_child: None,
            title_hover: false,
            scroll: 0.0,
            coast: Default::default(),
            tracking: false,
        })
    });
    paint(hwnd);
    let motion = LEVELS.with(|l| {
        let l = l.borrow();
        let level = l.iter().find(|x| x.hwnd == hwnd)?;
        level.surface.as_ref().map(Surface::motion)
    });
    let (cmd, rise) = match place {
        Place::Bar(a, _) => (SW_SHOW, crate::panel::rise(hwnd, a.y, dpi)),
        // A list in a list comes up beside its row: it only fades.
        Place::Beside(_) => (SW_SHOWNOACTIVATE, 0.0),
    };
    crate::panel::show(hwnd, cmd, motion, rise, crate::anim::PANEL_IN_MS);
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

impl Level {
    /// Scrolls by `by` rows. True if that moved the list.
    fn scroll_by(&mut self, by: f32) -> bool {
        let max = self.entries.len().saturating_sub(MAX_ROWS) as f32;
        let want = self.scroll + by;
        let mut to = want.clamp(0.0, max);
        if to != want {
            self.coast.stop(); // at the end
        }
        if !self.coast.gliding() {
            to = to.round(); // it comes to rest on whole rows
        }
        std::mem::replace(&mut self.scroll, to) != to
    }
}

fn row_rect(i: usize, scroll: f32) -> RectF {
    RectF::new(
        PAD,
        TITLE_H + PAD + (i as f32 - scroll) * ROW_H,
        WIDTH - 2.0 * PAD,
        ROW_H,
    )
}

/// The row at height `y`, if the list reaches down to it.
fn row_at(y: f32, scroll: f32) -> Option<usize> {
    let down = (y - TITLE_H - PAD) / ROW_H;
    (down < MAX_ROWS as f32).then(|| (scroll + down.max(0.0)).floor() as usize)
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
            lv.surface = Surface::panel(hwnd, w as u32, h as u32).ok();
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
                    if lv.waiting.is_some() {
                        "Loading…"
                    } else {
                        "Empty"
                    },
                    row_rect(0, 0.0).inset(12.0, 0.0),
                    13.0,
                    400,
                    false,
                    theme.text_dim,
                );
            }
            // Rows partly out of view while the list glides.
            p.push_clip(RectF::new(0.0, TITLE_H + PAD, wd, hd - TITLE_H - 2.0 * PAD));
            let first = lv.scroll.floor() as usize;
            for (i, e) in lv.entries.iter().enumerate().skip(first).take(MAX_ROWS + 1) {
                let rr = row_rect(i, lv.scroll);
                if lv.hover == Some(i) || lv.open_child == Some(i) {
                    p.fill_round_rect(rr, 6.0, theme.hover);
                }
                let ir = RectF::new(rr.x + 10.0, rr.y + (rr.h - 20.0) / 2.0, 20.0, 20.0);
                let bmp = match e.items {
                    Some(_) => None,
                    None => crate::icons::for_shortcut(&e.target, p.px(ir.w)),
                };
                match bmp {
                    Some(b) => p.bitmap(&b, ir, 1.0),
                    None => p.glyph(
                        if e.is_dir {
                            '\u{E8B7}'
                        } else {
                            crate::icons::shortcut_glyph(&e.target)
                        },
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
            p.pop_clip();
            let n = lv.entries.len();
            if n > MAX_ROWS {
                // Scroll position.
                let track = hd - TITLE_H - 2.0 * PAD;
                let thumb = (track * MAX_ROWS as f32 / n as f32).max(16.0);
                let top = TITLE_H + PAD + (track - thumb) * lv.scroll / (n - MAX_ROWS) as f32;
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
    let y = crate::util::lparam_point(lparam).y as f32;
    LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let depth = l.iter().position(|v| v.hwnd == hwnd)?;
        let lv = &l[depth];
        let s = lv.dpi as f32 / 96.0;
        let y = y / s;
        if y < TITLE_H {
            return Some((depth, Hit::Title));
        }
        let i = row_at(y, lv.scroll)?;
        (i < lv.entries.len()).then_some((depth, Hit::Row(i)))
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
            Some(items) => Listing::Ready(group_entries(items)),
            None => list_dir_soon(&e.target),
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

/// The row a key goes to from `at`, of `n`. None for a key that doesn't move.
fn step(key: VIRTUAL_KEY, at: Option<usize>, n: usize) -> Option<usize> {
    let last = n.checked_sub(1)?;
    Some(match (key, at) {
        (VK_DOWN, None) | (VK_HOME, _) => 0,
        (VK_UP, None) | (VK_END, _) => last,
        (VK_DOWN, Some(i)) => (i + 1) % n,
        (VK_UP, Some(i)) => i.checked_sub(1).unwrap_or(last),
        (VK_NEXT, i) => (i.unwrap_or(0) + MAX_ROWS - 1).min(last),
        (VK_PRIOR, i) => i.unwrap_or(0).saturating_sub(MAX_ROWS - 1),
        _ => return None,
    })
}

/// Lights row `i` of the list at `depth` and scrolls it into view.
fn light(depth: usize, i: usize) {
    let hwnd = LEVELS.with(|l| {
        let mut l = l.try_borrow_mut().ok()?;
        let lv = l.get_mut(depth)?;
        lv.hover = Some(i);
        lv.coast.stop();
        let (i, first) = (i as f32, lv.scroll);
        lv.scroll = first.clamp((i + 1.0 - MAX_ROWS as f32).max(0.0), i);
        Some(lv.hwnd)
    });
    if let Some(h) = hwnd {
        paint(h);
    }
}

/// A key pressed while a list is open: it goes to the one opened last.
/// False if it means nothing there.
fn key(key: VIRTUAL_KEY) -> bool {
    let Some((depth, at, n, dir)) = LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let lv = l.last()?;
        let dir = lv.hover.and_then(|i| lv.entries.get(i)).map(|e| e.is_dir);
        Some((l.len() - 1, lv.hover, lv.entries.len(), dir))
    }) else {
        return false;
    };
    match key {
        VK_RETURN | VK_RIGHT => {
            let Some(i) = at.filter(|_| key == VK_RETURN || dir == Some(true)) else {
                return true;
            };
            activate_row(depth, i);
            let filled = LEVELS.with(|l| {
                let l = l.borrow();
                l.get(depth + 1).is_some_and(|lv| !lv.entries.is_empty())
            });
            if filled {
                light(depth + 1, 0);
            }
        }
        VK_LEFT if depth > 0 => {
            close_from(depth);
            let parent = LEVELS.with(|l| {
                let mut l = l.borrow_mut();
                let lv = l.get_mut(depth - 1)?;
                lv.open_child.take().or(lv.hover)
            });
            light(depth - 1, parent.unwrap_or(0));
        }
        _ => match step(key, at, n) {
            Some(i) => light(depth, i),
            None => return false,
        },
    }
    true
}

/// A letter typed: on to the next name that starts with it.
fn typed(c: char) {
    let found = LEVELS.with(|l| {
        let l = l.try_borrow().ok()?;
        let lv = l.last()?;
        let n = lv.entries.len();
        let from = lv.hover.map_or(0, |i| i + 1);
        let low = c.to_lowercase().next()?;
        let starts = |i: &usize| {
            let first = lv.entries[*i].name.chars().next();
            first.and_then(|f| f.to_lowercase().next()) == Some(low)
        };
        let i = (0..n).map(|k| (from + k) % n).find(starts)?;
        Some((l.len() - 1, i))
    });
    if let Some((depth, i)) = found {
        light(depth, i);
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
            crate::util::post(hwnd, WM_CLOSE, 0, 0);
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
        WM_KEYDOWN if key(VIRTUAL_KEY(wparam.0 as u16)) => LRESULT(0),
        WM_CHAR => {
            let c = char::from_u32(wparam.0 as u32).filter(|c| !c.is_control() && *c != ' ');
            if let Some(c) = c {
                typed(c);
            }
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            let moved = LEVELS.with(|l| {
                let mut l = l.try_borrow_mut().ok()?;
                let lv = l.iter_mut().find(|v| v.hwnd == hwnd)?;
                let by = lv.coast.step(hwnd)?;
                lv.scroll_by(by).then_some(())
            });
            if moved.is_some() {
                paint(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let rows = crate::util::wheel_steps(wparam, 3.0);
            // The wheel goes to the focused (first) list; scroll the one under the pointer.
            let pt = crate::util::pointer();
            let target = WindowFromPoint(pt);
            let changed = LEVELS.with(|l| {
                let mut l = l.borrow_mut();
                let lv = l.iter_mut().find(|v| v.hwnd == target)?;
                let max = lv.entries.len().saturating_sub(MAX_ROWS) as f32;
                let room = match rows {
                    0 => false,
                    1.. => lv.scroll > 0.0,
                    _ => lv.scroll < max,
                };
                if !room {
                    return None;
                }
                // Whole rows, however finely the wheel turns.
                let by = lv.coast.turn(lv.hwnd, 120 * rows, -rows as f32);
                lv.scroll_by(by);
                Some(lv.hwnd)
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
                    lv.tracking = crate::util::track_leave(hwnd);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_found_while_the_list_glides() {
        let top = TITLE_H + PAD;
        assert_eq!(row_at(top + 1.0, 3.0), Some(3));
        assert_eq!(row_at(top + ROW_H - 1.0, 3.5), Some(4));
        // Every row is where it is drawn.
        let r = row_rect(7, 2.25);
        assert_eq!(row_at(r.y + 1.0, 2.25), Some(7));
        assert_eq!(row_at(top + MAX_ROWS as f32 * ROW_H, 0.0), None);
    }

    #[test]
    fn keys_go_through_the_rows() {
        assert_eq!(step(VK_DOWN, None, 3), Some(0));
        assert_eq!(step(VK_UP, None, 3), Some(2));
        assert_eq!(step(VK_DOWN, Some(2), 3), Some(0));
        assert_eq!(step(VK_UP, Some(0), 3), Some(2));
        assert_eq!(step(VK_NEXT, Some(0), 40), Some(MAX_ROWS - 1));
        assert_eq!(step(VK_NEXT, Some(38), 40), Some(39));
        assert_eq!(step(VK_PRIOR, Some(3), 40), Some(0));
        assert_eq!(step(VK_DOWN, None, 0), None);
        assert_eq!(step(VK_F5, Some(0), 3), None);
    }
}
