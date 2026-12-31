//! Live window previews over task buttons, drawn by DWM.
//!
//! Hovering a task button for a moment shows a small window above it with the
//! window's title, a close button and a live thumbnail. Moving between task
//! buttons swaps the preview at once, unless the pointer is on its way to the
//! preview and only crosses the other button. The preview stays while the
//! pointer is on it; click it to switch to the window, middle-click or the X
//! to close it, right-click for the window's menu.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::RectF;
use crate::theme::Theme;
use crate::trayui::{self, Popup};

const CLASS: &str = "Beckon.Preview";
const TIMER_SHOW: usize = 1;
const TIMER_HIDE: usize = 2;
const SHOW_DELAY: u32 = 300;
/// The next one shows at once this soon after the pointer left the last (ms).
const WARM: u64 = 300;
const HIDE_DELAY: u32 = 250;
/// A pointer that stops on its way to the preview for this long (ms) means the
/// button it is on.
const AIM_REST: u32 = 150;
const TIMER_METER: usize = 3;
/// Height of the audio row under a playing window's picture.
const AUDIO_H: f32 = 30.0;
/// Height of the app's own button row (thumbnail toolbar).
const BTN_H: f32 = 32.0;
const BTN_W: f32 = 36.0;

static AUDIO_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

static PEEK_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Peek starts after resting on a picture this long (ms).
const PEEK_DELAY: u32 = 1000;
const TIMER_PEEK: usize = 4;

/// "Peek at windows" on or off.
pub fn set_peek(on: bool) {
    PEEK_ON.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Windows' own peek (undocumented dwmapi ordinal 113, what the taskbar uses):
/// shows `target` alone and turns every other window into glass outlines;
/// `keep` stays on top (the preview strip). None ends the peek.
fn live_preview(target: Option<HWND>, keep: HWND) -> bool {
    type Peek = unsafe extern "system" fn(u32, HWND, HWND, u32, usize) -> i32;
    thread_local! {
        static FUNC: Option<Peek> = unsafe {
            use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
            LoadLibraryW(windows::core::w!("dwmapi.dll")).ok().and_then(|m| {
                GetProcAddress(m, windows::core::PCSTR(113 as *const u8))
                    .map(|f| std::mem::transmute::<_, Peek>(f))
            })
        };
    }
    FUNC.with(|f| {
        let Some(f) = f else { return false };
        unsafe {
            match target {
                Some(h) => f(1, h, keep, 3, 0) >= 0,
                None => f(0, HWND::default(), HWND::default(), 3, 0) >= 0,
            }
        }
    })
}

/// Ends a peek left on by a Beckon that was killed while peeking: Windows
/// would keep showing every other window as a glass outline.
pub fn end_stale_peek() {
    live_preview(None, HWND::default());
}

/// Ends a peek in progress.
fn end_peek(p: &mut Preview) {
    unsafe {
        let _ = KillTimer(Some(p.popup.hwnd), TIMER_PEEK);
    }
    if p.peeking.take().is_some() {
        live_preview(None, p.popup.hwnd);
    }
}

/// The window to peek at: the hovered picture's, unless the pointer is on its
/// close button, one of its thumbnail toolbar buttons or its volume row, or a
/// volume slider is being dragged.
fn peek_target(p: &Preview) -> Option<HWND> {
    if p.btn_hover.is_some() || p.audio_hover.is_some() || p.drag.is_some() {
        return None;
    }
    p.hover
        .and_then(|(i, close)| (!close).then(|| p.cells.get(i).map(|c| c.hwnd)).flatten())
}

/// The hovered picture changed: peek at it now if already peeking, else after a rest.
fn peek_hover(p: &mut Preview) {
    let target = peek_target(p);
    unsafe {
        let _ = KillTimer(Some(p.popup.hwnd), TIMER_PEEK);
    }
    match (target, p.peeking) {
        (None, Some(_)) => end_peek(p),
        (Some(t), Some(cur)) if t != cur => {
            if live_preview(Some(t), p.popup.hwnd) {
                p.peeking = Some(t);
            }
        }
        (Some(_), None) if PEEK_ON.load(std::sync::atomic::Ordering::Relaxed) => unsafe {
            SetTimer(Some(p.popup.hwnd), TIMER_PEEK, PEEK_DELAY, None);
        },
        _ => {}
    }
}

/// "Audio controls on previews" on or off.
pub fn set_audio(on: bool) {
    AUDIO_ON.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Audio controls for a window whose app has sound: they act on the whole app
/// (Windows can't tell browser windows apart: they share one audio process).
struct AudioRow {
    apps: std::rc::Rc<Vec<crate::audio::App>>,
    /// This window is the one playing (title matches the song, or it's the
    /// app's only window here): a speaker next to its title.
    here: bool,
    /// What it's playing, when Windows reports it (id): play/pause and next.
    media: Option<u64>,
}

impl AudioRow {
    fn volume(&self) -> f32 {
        self.apps.first().map_or(0.0, |a| a.volume())
    }
    fn muted(&self) -> bool {
        self.apps.first().is_some_and(|a| a.muted())
    }
    fn peak(&self) -> f32 {
        self.apps.iter().map(|a| a.peak()).fold(0.0, f32::max)
    }
    fn set_volume(&self, v: f32) {
        for a in self.apps.iter() {
            a.set_volume(v);
        }
        crate::audio::app_changed();
    }
    fn toggle_mute(&self) {
        let m = !self.muted();
        for a in self.apps.iter() {
            a.set_muted(m);
        }
        crate::audio::app_changed();
    }
}

/// What the audio row draws: volume, muted, level, playing here, and with media
/// buttons, whether that media is playing.
type Sound = (f32, bool, f32, bool, Option<bool>);
/// A volume row as drawn, in whole steps: volume, muted, level, playing.
type Meter = (u16, bool, u16, Option<bool>);

/// Volume, muted, level, playing here, and whether its media plays (None:
/// no media buttons), for every row that shows sound.
fn sounds(p: &Preview) -> Vec<Option<Sound>> {
    let media = crate::media::all();
    let playing = |id: u64| media.iter().any(|n| n.id == id && n.playing);
    p.cells
        .iter()
        .map(|c| {
            let a = c.audio.as_ref()?;
            Some((
                a.volume(),
                a.muted(),
                a.peak(),
                a.here,
                a.media.map(playing),
            ))
        })
        .collect()
}

/// How long the level meter is, 0 to 1.
fn level(volume: f32, muted: bool, peak: f32) -> f32 {
    if muted {
        0.0
    } else {
        (peak * volume).clamp(0.0, 1.0)
    }
}

/// Parts of the audio row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    Mute,
    Slider,
    Play,
    Next,
    /// Anywhere else in the row: does nothing.
    Row,
}

/// The audio row of a cell, and its parts.
fn audio_rect(cell: RectF) -> RectF {
    RectF::new(
        cell.x + PAD,
        cell.y + cell.h - AUDIO_H,
        cell.w - 2.0 * PAD,
        AUDIO_H - 4.0,
    )
}

fn part_rects(row: RectF, media: bool) -> [(Part, RectF); 4] {
    let b = 24.0;
    let cy = row.y + (row.h - b) / 2.0;
    let mute = RectF::new(row.x, cy, b, b);
    let next = RectF::new(row.x + row.w - b, cy, b, b);
    let play = RectF::new(next.x - b - 2.0, cy, b, b);
    let right = if media {
        play.x - 6.0
    } else {
        row.x + row.w - 36.0
    };
    let slider = RectF::new(
        mute.x + b + 6.0,
        row.y,
        (right - mute.x - b - 6.0).max(10.0),
        row.h,
    );
    let none = RectF::new(0.0, 0.0, 0.0, 0.0);
    [
        (Part::Mute, mute),
        (Part::Slider, slider),
        (Part::Play, if media { play } else { none }),
        (Part::Next, if media { next } else { none }),
    ]
}

/// Which audio part of which cell is at (x, y).
fn audio_hit(p: &Preview, x: f32, y: f32) -> Option<(usize, Part)> {
    p.cells.iter().enumerate().find_map(|(i, c)| {
        let a = c.audio.as_ref()?;
        let row = audio_rect(c.rect);
        if !row.contains(x, y) {
            return None;
        }
        let part = part_rects(row, a.media.is_some())
            .into_iter()
            .find(|(_, r)| r.contains(x, y))
            .map(|(k, _)| k);
        // Elsewhere in the row does nothing (it never switches windows).
        Some((i, part.unwrap_or(Part::Row)))
    })
}

fn slider_value(c: &Cell, x: f32) -> f32 {
    let Some(a) = c.audio.as_ref() else {
        return 0.0;
    };
    let r = part_rects(audio_rect(c.rect), a.media.is_some())[1].1;
    ((x - r.x) / r.w).clamp(0.0, 1.0)
}

/// Audio controls for each target, when its app has sound.
fn audio_rows(targets: &[HWND]) -> Vec<Option<AudioRow>> {
    if !AUDIO_ON.load(std::sync::atomic::Ordering::Relaxed) {
        return targets.iter().map(|_| None).collect();
    }
    let keys: Vec<Option<String>> = targets
        .iter()
        .map(|t| crate::audio::key_of_window(*t))
        .collect();
    let playing_now = crate::media::all();
    let mut rows: Vec<Option<AudioRow>> = Vec::new();
    let mut seen: Vec<(String, std::rc::Rc<Vec<crate::audio::App>>)> = Vec::new();
    for (t, key) in targets.iter().zip(&keys) {
        let Some(key) = key else {
            rows.push(None);
            continue;
        };
        let apps = match seen.iter().find(|(k, _)| k == key) {
            Some((_, a)) => a.clone(),
            None => {
                let a = std::rc::Rc::new(crate::audio::app_sessions(key));
                seen.push((key.clone(), a.clone()));
                a
            }
        };
        let playing = apps.iter().any(|a| a.playing);
        let muted = apps.first().is_some_and(|a| a.muted());
        if apps.is_empty() || !(playing || muted) {
            rows.push(None);
            continue;
        }
        let exe = key.rsplit('\\').next().unwrap_or(key);
        let media =
            crate::media::of_window(&playing_now, &crate::util::window_text(*t), exe).map(|n| n.id);
        let alone = keys.iter().filter(|k| k.as_deref() == Some(key)).count() == 1;
        rows.push(Some(AudioRow {
            apps,
            here: playing && (media.is_some() || alone),
            media,
        }));
    }
    rows
}
const PAD: f32 = 8.0;
const TITLE_H: f32 = 28.0;
const MAX_W: f32 = 260.0;
const MAX_H: f32 = 160.0;

struct Cell {
    hwnd: HWND,
    title: String,
    /// The whole cell (title row + thumbnail), in DIPs.
    rect: RectF,
    close: RectF,
    thumb: isize,
    /// Where the thumbnail (or saved picture) goes, in DIPs.
    thumb_rect: RectF,
    /// "Minimized" / "Other desktop" when no live thumbnail can show.
    tag: Option<&'static str>,
    /// Volume controls when the window's app has sound.
    audio: Option<AudioRow>,
    /// Where the app's own buttons row goes (when it has one).
    btn_row: Option<RectF>,
}

/// The app's buttons in a cell's row, centered: (rect, button).
fn button_rects(row: RectF, hwnd: HWND) -> Vec<(RectF, crate::thumbbar::Button)> {
    let list = crate::thumbbar::buttons(hwnd);
    let total = list.len() as f32 * (BTN_W + 4.0) - 4.0;
    let mut x = row.x + (row.w - total) / 2.0;
    list.into_iter()
        .map(|b| {
            let r = RectF::new(x, row.y + (row.h - 28.0) / 2.0, BTN_W, 28.0);
            x += BTN_W + 4.0;
            (r, b)
        })
        .collect()
}

/// The app button under (x, y): (cell, button id, flags).
fn button_hit(p: &Preview, x: f32, y: f32) -> Option<(usize, u32, u32)> {
    p.cells.iter().enumerate().find_map(|(i, c)| {
        let row = c.btn_row?;
        if !row.contains(x, y) {
            return None;
        }
        button_rects(row, c.hwnd)
            .into_iter()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, b)| (i, b.id, b.flags))
    })
}

/// Redraws the preview if it is up (an app changed its buttons).
pub fn repaint() {
    if is_visible() {
        paint();
    }
}

struct Preview {
    popup: Popup,
    /// The windows shown, if visible.
    shown: Option<Vec<HWND>>,
    /// The windows to show when the delay ends, with where and how.
    pending: Option<(Vec<HWND>, POINT, bool, Theme)>,
    /// `pending` waits because the pointer is on its way to the shown ones.
    held: bool,
    cells: Vec<Cell>,
    /// Hovered cell, and whether on its close button.
    hover: Option<(usize, bool)>,
    /// Hovered audio control.
    audio_hover: Option<(usize, Part)>,
    /// What the volume rows showed at the last meter tick, to repaint only
    /// when something on them moved.
    meter: Vec<Option<Meter>>,
    /// Hovered app button: (cell, id), and its tooltip (shown as the title).
    btn_hover: Option<(usize, u32)>,
    btn_tip: Option<String>,
    /// The cell whose volume slider is being dragged.
    drag: Option<usize>,
    tracking: bool,
    /// The window Windows is peeking at.
    peeking: Option<HWND>,
    pictures: crate::panel::Pictures,
    /// Where the shown strip is anchored, and whether it opens above.
    anchor: POINT,
    above: bool,
    /// How much the pictures are shrunk to fit, and the strip's height (DIPs).
    shrink: f32,
    height: f32,
}

/// A window of the strip was closed: the next one goes under the pointer, so
/// several can be closed without moving it.
#[derive(Clone, Copy)]
struct Closed {
    /// Which one it was, counted from the left.
    cell: usize,
    /// By its X, rather than with a middle-click.
    by_x: bool,
    /// Where the pointer is (screen pixels).
    x: i32,
}

thread_local! {
    static PREVIEW: RefCell<Option<Preview>> = const { RefCell::new(None) };
    static AIM: RefCell<crate::aim::Aim> = RefCell::default();
    static LEFT: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    PREVIEW.with(|p| p.try_borrow_mut().ok()?.as_mut().map(f))
}

fn ensure() -> Option<HWND> {
    if let Some(h) = with(|p| p.popup.hwnd) {
        return Some(h);
    }
    let popup = Popup::create(
        CLASS,
        Some(wndproc),
        WS_EX_NOACTIVATE,
        Theme::current(crate::config::ThemeMode::System, false),
    )?;
    let hwnd = popup.hwnd;
    PREVIEW.with(|p| {
        *p.borrow_mut() = Some(Preview {
            popup,
            shown: None,
            pending: None,
            held: false,
            cells: Vec::new(),
            hover: None,
            audio_hover: None,
            meter: Vec::new(),
            btn_hover: None,
            btn_tip: None,
            drag: None,
            tracking: false,
            peeking: None,
            pictures: Default::default(),
            anchor: POINT::default(),
            above: true,
            shrink: 1.0,
            height: 0.0,
        })
    });
    Some(hwnd)
}

/// The pointer is over a bar button with these windows (most recent first);
/// `anchor` is the button's outer edge center in screen pixels.
pub fn hover(targets: Vec<HWND>, anchor: POINT, above: bool, theme: Theme) {
    if targets.is_empty() {
        leave();
        return;
    }
    let Some(hwnd) = ensure() else { return };
    let showing = with(|p| {
        p.pending = Some((targets.clone(), anchor, above, theme));
        p.shown.clone()
    })
    .flatten();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_HIDE);
        match showing {
            Some(h) if h == targets => {
                with(|p| {
                    p.pending = None;
                    p.held = false;
                });
                let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            }
            // Only crossing this button on the way to the preview?
            Some(_) if aimed_at(hwnd) => {
                with(|p| p.held = true);
                SetTimer(Some(hwnd), TIMER_SHOW, AIM_REST, None);
            }
            // One preview is up already: swap without waiting.
            Some(_) => show_pending(),
            None if just_left() => show_pending(),
            None => {
                SetTimer(Some(hwnd), TIMER_SHOW, SHOW_DELAY, None);
            }
        }
    }
}

/// Whether the pointer is on its way to the preview.
fn aimed_at(hwnd: HWND) -> bool {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    AIM.with(|a| {
        a.borrow()
            .heads_for(&r, crate::util::pointer(), crate::util::now_ms())
    })
}

/// The pointer moved over the bar, or whatever else has buttons with previews.
/// A swap that waits goes through once it isn't on its way to the preview.
pub fn pointer_moved() {
    let moved = AIM.with(|a| {
        a.borrow_mut()
            .moved(crate::util::pointer(), crate::util::now_ms())
    });
    let Some(Some(hwnd)) = with(|p| p.held.then_some(p.popup.hwnd)) else {
        return;
    };
    if !aimed_at(hwnd) {
        show_pending();
    } else if moved {
        unsafe {
            SetTimer(Some(hwnd), TIMER_SHOW, AIM_REST, None);
        }
    }
}

/// A preview closed a moment ago because the pointer left it.
fn just_left() -> bool {
    LEFT.with(|c| {
        c.get()
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(WARM))
    })
}

/// The pointer left the task buttons. The preview closes unless it moves onto it.
pub fn leave() {
    let Some(hwnd) = with(|p| {
        p.pending = None;
        p.held = false;
        p.popup.hwnd
    }) else {
        return;
    };
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_SHOW);
        // The bar's "mouse left" can arrive after the pointer already reached
        // the preview (a quick jump over the gap): then keep it up.
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() && is_visible() && WindowFromPoint(pt) == hwnd {
            return;
        }
        SetTimer(Some(hwnd), TIMER_HIDE, HIDE_DELAY, None);
    }
}

pub fn is_visible() -> bool {
    with(|p| p.shown.is_some()).unwrap_or(false)
}

/// The preview's window, once it was made.
pub fn window() -> Option<HWND> {
    with(|p| p.popup.hwnd)
}

/// True if the shown preview covers this screen point.
pub fn contains(pt: POINT) -> bool {
    let Some(Some(hwnd)) = with(|p| p.shown.is_some().then_some(p.popup.hwnd)) else {
        return false;
    };
    let mut r = windows::Win32::Foundation::RECT::default();
    let got = unsafe { GetWindowRect(hwnd, &mut r).is_ok() };
    got && pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}

/// The pointer left the preview: nothing in it is hovered, and it hides soon.
fn pointer_left() {
    with(|p| {
        p.tracking = false;
        p.hover = None;
        p.audio_hover = None;
        p.btn_hover = None;
        p.btn_tip = None;
        end_peek(p);
    });
    // One that is closing must not call off the next one.
    if is_visible() {
        leave();
    }
}

fn drop_thumbs(p: &mut Preview) {
    for c in p.cells.drain(..) {
        if c.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(c.thumb);
            }
        }
    }
}

/// Takes the live picture of one window off. Its saved one, which is drawn
/// below it, stays.
fn drop_thumb_of(target: HWND) {
    with(|p| {
        for c in p.cells.iter_mut().filter(|c| c.hwnd == target) {
            let thumb = std::mem::take(&mut c.thumb);
            if thumb != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(thumb);
                }
            }
        }
    });
}

/// Closes the preview now (it fades out, but takes no more input).
pub fn hide() {
    crate::app::schedule_trim();
    let popup = with(|p| {
        end_peek(p);
        p.pending = None;
        p.held = false;
        let was_shown = p.shown.take().is_some();
        p.hover = None;
        p.audio_hover = None;
        p.drag = None;
        let thumbs = p.cells.drain(..).map(|c| c.thumb).collect();
        if was_shown {
            p.pictures
                .leave(p.popup.hwnd, thumbs, crate::anim::POPUP_OUT_MS);
        }
        unsafe {
            let _ = KillTimer(Some(p.popup.hwnd), TIMER_METER);
            let _ = KillTimer(Some(p.popup.hwnd), TIMER_SHOW);
            let _ = KillTimer(Some(p.popup.hwnd), TIMER_HIDE);
        }
        (p.popup.hwnd, p.popup.motion())
    });
    if let Some((hwnd, motion)) = popup {
        crate::panel::leave(hwnd, motion, crate::anim::POPUP_OUT_MS);
    }
}

fn show_pending() {
    let pending = with(|p| {
        p.held = false;
        p.pending.take()
    });
    if let Some((targets, anchor, above, theme)) = pending.flatten() {
        show(targets, anchor, above, theme, None);
    }
}

/// Shows these windows. `closed`: the one that just went from the strip.
fn show(targets: Vec<HWND>, anchor: POINT, above: bool, theme: Theme, closed: Option<Closed>) {
    let targets: Vec<HWND> = targets
        .into_iter()
        .filter(|t| unsafe { IsWindow(Some(*t)).as_bool() })
        .collect();
    if targets.is_empty() {
        hide();
        return;
    }
    let _probe = crate::stats::probe("open preview");
    let (_, work, dpi) = crate::monitors::at(anchor);
    let s = dpi as f32 / 96.0;
    // Shrink the cells when many windows would not fit across the screen.
    let room = (work.right - work.left) as f32 / s - 16.0;
    let n = targets.len() as f32;
    let k_fit = ((room - PAD) / n - 2.0 * PAD) / MAX_W;
    // The rest of a strip keeps its size, so the next X is where the last was.
    let kept = closed.and_then(|_| with(|p| (p.shrink, p.height)));
    let scale = kept.map_or(k_fit.clamp(0.45, 1.0), |(shrink, _)| shrink);
    let (box_w, box_h) = (MAX_W * scale, MAX_H * scale);
    let audio_v = audio_rows(&targets);
    let any_audio = audio_v.iter().any(Option::is_some);
    let mut audio = audio_v.into_iter();
    let any_buttons = targets
        .iter()
        .any(|t| !crate::thumbbar::buttons(*t).is_empty());
    let extra_h = if any_audio { AUDIO_H } else { 0.0 } + if any_buttons { BTN_H } else { 0.0 };
    let shown = with(|p| {
        drop_thumbs(p);
        p.pictures.enter(p.popup.hwnd, crate::anim::POPUP_IN_MS);
        let mut cells = Vec::new();
        let mut x = PAD;
        let mut sizes = Vec::new();
        for t in &targets {
            let tag = crate::snapshot::tag(*t);
            let saved = crate::snapshot::size_of(*t).map(|(w, h)| SIZE {
                cx: w as i32,
                cy: h as i32,
            });
            // A minimized window with no saved picture: Windows usually keeps
            // its last frame for previews, sized as the restored window.
            let minimized_unseen = tag == Some("Minimized") && saved.is_none();
            let thumb = if tag.is_some() && !minimized_unseen {
                0
            } else {
                if tag.is_none() {
                    crate::snapshot::on_preview(*t);
                }
                unsafe { DwmRegisterThumbnail(p.popup.hwnd, *t) }.unwrap_or(0)
            };
            let src = if minimized_unseen {
                crate::snapshot::normal_size(*t)
                    .map_or(SIZE { cx: 16, cy: 9 }, |(w, h)| SIZE { cx: w, cy: h })
            } else if thumb != 0 {
                unsafe { DwmQueryThumbnailSourceSize(thumb) }
                    .ok()
                    .or(saved)
                    .unwrap_or(SIZE { cx: 16, cy: 9 })
            } else {
                saved.unwrap_or(SIZE { cx: 16, cy: 9 })
            };
            let (sw, sh) = (src.cx.max(1) as f32, src.cy.max(1) as f32);
            let k = (box_w / sw).min(box_h / sh);
            let (tw, th) = ((sw * k).max(120.0 * scale), (sh * k).max(40.0));
            sizes.push((tw, th));
            let rect = RectF::new(x, 0.0, tw + 2.0 * PAD, TITLE_H + th + PAD + extra_h);
            cells.push(Cell {
                hwnd: *t,
                title: crate::util::window_text(*t),
                rect,
                close: RectF::new(rect.x + rect.w - PAD - 24.0, 2.0, 24.0, 24.0),
                thumb,
                thumb_rect: RectF::new(x + PAD, TITLE_H, tw, th),
                tag,
                audio: audio.next().flatten(),
                btn_row: None,
            });
            x += tw + 2.0 * PAD;
        }
        let hd = cells.iter().map(|c| c.rect.h).fold(0.0, f32::max);
        let hd = kept.map_or(hd, |(_, height)| hd.max(height));
        let wd = x;
        let (w, h) = ((wd * s).round() as i32, (hd * s).round() as i32);
        p.popup.dpi = dpi;
        p.popup.size = (w, h);
        p.popup.theme = theme;
        p.shown = Some(targets.clone());
        p.hover = None;
        p.anchor = anchor;
        p.above = above;
        p.shrink = scale;
        p.height = hd;
        let mut at = anchor;
        if let Some(closed) = closed {
            let (rect, close) = next_after(&cells, closed.cell);
            let spot = if closed.by_x { close } else { rect };
            let center = closed.x - ((spot.x + spot.w / 2.0) * s).round() as i32 + w / 2;
            at.x = center.clamp(work.left, work.right - 1);
        }
        trayui::place(p.popup.hwnd, at, above, w, h, (8.0 * s) as i32);
        for (c, (tw, th)) in cells.iter_mut().zip(sizes) {
            c.rect.h = hd;
            if any_buttons && !crate::thumbbar::buttons(c.hwnd).is_empty() {
                let below = if any_audio { AUDIO_H } else { 0.0 };
                c.btn_row = Some(RectF::new(
                    c.rect.x + PAD,
                    c.rect.y + c.rect.h - below - BTN_H,
                    c.rect.w - 2.0 * PAD,
                    BTN_H,
                ));
            }
            if c.thumb == 0 {
                continue;
            }
            let dest = RECT {
                left: ((c.rect.x + PAD) * s).round() as i32,
                top: (TITLE_H * s).round() as i32,
                right: ((c.rect.x + PAD + tw) * s).round() as i32,
                bottom: ((TITLE_H + th) * s).round() as i32,
            };
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_OPACITY
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: dest,
                opacity: p.pictures.opacity(),
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
                ..Default::default()
            };
            let _ = unsafe { DwmUpdateThumbnailProperties(c.thumb, &props) };
        }
        p.cells = cells;
        p.audio_hover = None;
        p.drag = None;
        unsafe {
            if any_audio {
                // 15 times a second is smooth enough for a level meter.
                SetTimer(Some(p.popup.hwnd), TIMER_METER, 66, None);
            } else {
                let _ = KillTimer(Some(p.popup.hwnd), TIMER_METER);
            }
        }
        p.popup.hwnd
    });
    if let Some(hwnd) = shown {
        paint();
        let motion = with(|p| p.popup.motion()).flatten();
        crate::panel::show(
            hwnd,
            SW_SHOWNOACTIVATE,
            motion,
            0.0,
            crate::anim::POPUP_IN_MS,
        );
    }
}

/// The cell that takes the place of the closed one, the last if that was the
/// last: its whole rect and its X.
fn next_after(cells: &[Cell], closed: usize) -> (RectF, RectF) {
    let next = &cells[closed.min(cells.len() - 1)];
    (next.rect, next.close)
}

fn paint() {
    with(|p| {
        if p.shown.is_none() {
            // Fading out: it keeps showing what it showed.
            return;
        }
        let (w, h) = p.popup.size;
        let s = p.popup.scale();
        let (wd, hd) = (w as f32 / s, h as f32 / s);
        let theme = p.popup.theme;
        let cells: Vec<(RectF, RectF, String, HWND, bool)> = p
            .cells
            .iter()
            .map(|c| (c.rect, c.close, c.title.clone(), c.hwnd, c.thumb == 0))
            .collect();
        let extra: Vec<(RectF, Option<&'static str>)> =
            p.cells.iter().map(|c| (c.thumb_rect, c.tag)).collect();
        let sound = sounds(p);
        let audio_hover = p.audio_hover;
        let btn_hover = p.btn_hover;
        let btn_tip = p.btn_tip.clone();
        let rows: Vec<Option<RectF>> = p.cells.iter().map(|c| c.btn_row).collect();
        let hover = p.hover;
        let active = crate::winlist::active();
        let dpi = p.popup.dpi;
        if let Some(surf) = p.popup.surface() {
            surf.draw(dpi as f32, |pt| {
                let r = RectF::new(0.0, 0.0, wd, hd);
                pt.fill_round_rect(r, 8.0, trayui::panel(&theme));
                pt.stroke_round_rect(r, 8.0, theme.bar_border, 1.0);
                let many = cells.len() > 1;
                for (i, (cell, close, title, hwnd, no_thumb)) in cells.iter().enumerate() {
                    let hovered = hover.map(|(h, _)| h) == Some(i);
                    if many && hovered {
                        pt.fill_round_rect(cell.inset(2.0, 2.0), 6.0, theme.hover);
                    } else if many && active == Some(*hwnd) {
                        pt.fill_round_rect(cell.inset(2.0, 2.0), 6.0, theme.hover.fade(0.5));
                    }
                    let icon = crate::icons::for_window(*hwnd, pt.px(16.0));
                    let mut tx = cell.x + PAD + 2.0;
                    if let Some(b) = &icon {
                        pt.bitmap(b, RectF::new(tx, (TITLE_H - 16.0) / 2.0, 16.0, 16.0), 1.0);
                        tx += 22.0;
                    }
                    let mut title_right = close.x - 4.0;
                    if let Some((v, m, _, true, _)) = sound[i] {
                        // This window is the one playing.
                        let g = crate::audio::glyph((v * 100.0).round() as u32, m);
                        let gr = RectF::new(title_right - 18.0, (TITLE_H - 18.0) / 2.0, 18.0, 18.0);
                        pt.glyph(g, gr, 11.0, theme.accent);
                        title_right = gr.x - 2.0;
                    }
                    let title = match (&btn_tip, btn_hover) {
                        (Some(t), Some((bi, _))) if bi == i => t,
                        _ => title,
                    };
                    pt.text(
                        title,
                        RectF::new(tx, 0.0, title_right - tx, TITLE_H),
                        12.0,
                        400,
                        false,
                        theme.text,
                    );
                    if hover == Some((i, true)) {
                        pt.fill_round_rect(*close, 4.0, crate::render::Rgba::hex(0xC42B1C, 1.0));
                    }
                    if !many || hovered {
                        pt.glyph('\u{E8BB}', *close, 10.0, theme.text);
                    }
                    let (tr, tag) = extra[i];
                    // The saved picture sits under a live thumbnail too, so a
                    // window that draws nothing into DWM still shows something.
                    let pictured = crate::snapshot::draw(pt, *hwnd, tr);
                    if let (true, Some(tag)) = (pictured, tag) {
                        crate::snapshot::draw_tag(pt, tag, tr);
                    }
                    if let Some(row) = rows[i] {
                        for (r, b) in button_rects(row, *hwnd) {
                            use crate::thumbbar::{
                                THBF_DISABLED, THBF_NOBACKGROUND, THBF_NONINTERACTIVE,
                            };
                            let off = b.flags & THBF_DISABLED != 0;
                            let plain = b.flags & (THBF_NOBACKGROUND | THBF_NONINTERACTIVE) != 0;
                            if !plain && !off && btn_hover == Some((i, b.id)) {
                                pt.fill_round_rect(r, 4.0, theme.hover);
                            } else if !plain {
                                pt.stroke_round_rect(r, 4.0, theme.bar_border, 1.0);
                            }
                            let ir = RectF::new(
                                r.x + (r.w - 16.0) / 2.0,
                                r.y + (r.h - 16.0) / 2.0,
                                16.0,
                                16.0,
                            );
                            let bmp = (b.icon != 0)
                                .then(|| {
                                    crate::icons::for_hicon(
                                        b.key,
                                        HICON(b.icon as *mut _),
                                        pt.px(ir.w),
                                    )
                                })
                                .flatten();
                            match bmp {
                                Some(bm) => pt.bitmap(&bm, ir, if off { 0.4 } else { 1.0 }),
                                None => pt.text(
                                    &b.tip.chars().take(2).collect::<String>(),
                                    r,
                                    11.0,
                                    400,
                                    true,
                                    if off { theme.text_dim } else { theme.text },
                                ),
                            }
                        }
                    }
                    if let Some((v, m, peak, _, media)) = sound[i] {
                        let row = audio_rect(*cell);
                        let parts = part_rects(row, media.is_some());
                        let hov = |k: Part| audio_hover == Some((i, k));
                        let (mr, sr, pr, nr) = (parts[0].1, parts[1].1, parts[2].1, parts[3].1);
                        if hov(Part::Mute) {
                            pt.fill_round_rect(mr, 4.0, theme.hover);
                        }
                        let g = crate::audio::glyph((v * 100.0).round() as u32, m);
                        pt.glyph(g, mr, 12.0, if m { theme.text_dim } else { theme.text });
                        // Track, level meter and knob.
                        let cy = sr.y + sr.h / 2.0;
                        let track = RectF::new(sr.x + 6.0, cy - 2.0, (sr.w - 12.0).max(1.0), 4.0);
                        pt.fill_round_rect(track, 2.0, theme.text_dim.fade(0.3));
                        let fill_c = if m { theme.text_dim } else { theme.accent };
                        pt.fill_round_rect(
                            RectF::new(track.x, track.y, track.w * v, track.h),
                            2.0,
                            fill_c,
                        );
                        let level = level(v, m, peak);
                        if level > 0.005 {
                            pt.fill_round_rect(
                                RectF::new(track.x, track.y + 6.0, track.w * level, 2.0),
                                1.0,
                                theme.accent.fade(0.6),
                            );
                        }
                        let kr = if hov(Part::Slider) { 7.0 } else { 6.0 };
                        pt.fill_circle(track.x + track.w * v, cy, kr, fill_c);
                        if let Some(media_playing) = media {
                            if hov(Part::Play) {
                                pt.fill_round_rect(pr, 4.0, theme.hover);
                            }
                            if hov(Part::Next) {
                                pt.fill_round_rect(nr, 4.0, theme.hover);
                            }
                            pt.glyph(
                                crate::media::play_glyph(media_playing),
                                pr,
                                12.0,
                                theme.text,
                            );
                            pt.glyph('\u{E893}', nr, 12.0, theme.text);
                        } else {
                            let pct = format!("{}", (v * 100.0).round() as u32);
                            let tr =
                                RectF::new(sr.x + sr.w, row.y, row.x + row.w - sr.x - sr.w, row.h);
                            pt.text(&pct, tr, 11.0, 400, true, theme.text_dim);
                        }
                    }
                    if (*no_thumb || tag.is_some()) && !pictured {
                        let b = tr;
                        pt.fill_round_rect(b, 6.0, theme.text_dim.fade(0.12));
                        if let Some(tag) = tag {
                            crate::snapshot::draw_tag(pt, tag, b);
                        }
                        let sz = 32.0f32.min(b.h - 4.0).max(12.0);
                        let ir = RectF::new(b.x + (b.w - sz) / 2.0, b.y + (b.h - sz) / 2.0, sz, sz);
                        if let Some(bm) = &icon {
                            pt.bitmap(bm, ir, 0.8);
                        }
                    }
                }
            });
        }
    });
}

fn dip(lparam: LPARAM) -> Option<(f32, f32)> {
    with(|p| p.popup.dip(lparam))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // On its way out it is only a picture.
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP
        | WM_MOUSEWHEEL
            if !is_visible() =>
        {
            LRESULT(0)
        }
        crate::anim::WM_FRAME => {
            with(|p| p.pictures.frame(hwnd, p.cells.iter().map(|c| c.thumb)));
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SHOW => {
            let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            show_pending();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            if is_visible() {
                LEFT.with(|c| c.set(Some(std::time::Instant::now())));
            }
            hide();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PEEK => {
            let _ = KillTimer(Some(hwnd), TIMER_PEEK);
            with(|p| {
                if let Some(t) = peek_target(p) {
                    if live_preview(Some(t), p.popup.hwnd) {
                        p.peeking = Some(t);
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_METER => {
            // Only when a row would look different: a quiet or paused app
            // used to cost a full repaint 20 times a second all the same.
            let _probe = crate::stats::probe("preview meters");
            let changed = with(|p| {
                let now: Vec<Option<Meter>> = sounds(p)
                    .into_iter()
                    .map(|s| {
                        let (v, m, peak, _, media) = s?;
                        Some((
                            (v * 200.0).round() as u16,
                            m,
                            (level(v, m, peak) * 120.0).round() as u16,
                            media,
                        ))
                    })
                    .collect();
                let changed = now != p.meter;
                p.meter = now;
                changed
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let started = dip(lparam)
                .and_then(|(x, y)| {
                    with(|p| match audio_hit(p, x, y) {
                        Some((i, Part::Slider)) => {
                            p.drag = Some(i);
                            end_peek(p);
                            let v = slider_value(&p.cells[i], x);
                            if let Some(a) = p.cells[i].audio.as_ref() {
                                a.set_volume(v);
                            }
                            true
                        }
                        _ => false,
                    })
                })
                .unwrap_or(false);
            if started {
                SetCapture(hwnd);
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // Wheel over the audio row changes the app's volume.
            let mut pt = crate::util::lparam_point(lparam);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            let delta = crate::util::wheel_delta(wparam);
            let changed = with(|p| {
                let s = p.popup.scale();
                let (i, _) = audio_hit(p, pt.x as f32 / s, pt.y as f32 / s)?;
                let a = p.cells[i].audio.as_ref()?;
                let step = delta as f32 / 120.0 * 0.02;
                a.set_volume((a.volume() + step).clamp(0.0, 1.0));
                Some(())
            })
            .flatten();
            if changed.is_some() {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let _ = KillTimer(Some(hwnd), TIMER_HIDE);
            // It got here: the button it crossed is forgotten.
            if with(|p| std::mem::take(&mut p.held)) == Some(true) {
                let _ = KillTimer(Some(hwnd), TIMER_SHOW);
                with(|p| p.pending = None);
            }
            let dragged = dip(lparam)
                .and_then(|(x, _)| {
                    with(|p| {
                        let i = p.drag?;
                        let v = slider_value(&p.cells[i], x);
                        p.cells[i].audio.as_ref()?.set_volume(v);
                        Some(())
                    })
                })
                .flatten();
            if dragged.is_some() {
                paint();
                return LRESULT(0);
            }
            let changed = dip(lparam).and_then(|(x, y)| {
                with(|p| {
                    let bh = button_hit(p, x, y)
                        .filter(|(_, _, f)| {
                            f & (crate::thumbbar::THBF_DISABLED
                                | crate::thumbbar::THBF_NONINTERACTIVE)
                                == 0
                        })
                        .map(|(i, id, _)| (i, id));
                    let btn_moved = std::mem::replace(&mut p.btn_hover, bh) != bh;
                    if btn_moved {
                        let tip = bh.and_then(|(i, id)| {
                            crate::thumbbar::buttons(p.cells[i].hwnd)
                                .into_iter()
                                .find(|b| b.id == id)
                                .map(|b| b.tip)
                        });
                        p.btn_tip = tip.filter(|t| !t.is_empty());
                    }
                    let ah = audio_hit(p, x, y);
                    let audio_moved = std::mem::replace(&mut p.audio_hover, ah) != ah;
                    if !p.tracking {
                        p.tracking = crate::util::track_leave(hwnd);
                    }
                    let on = p
                        .cells
                        .iter()
                        .position(|c| c.rect.contains(x, y))
                        .map(|i| (i, p.cells[i].close.contains(x, y)));
                    let moved = std::mem::replace(&mut p.hover, on) != on;
                    if moved || btn_moved || audio_moved {
                        peek_hover(p);
                    }
                    moved | audio_moved | btn_moved
                })
            });
            if changed == Some(true) {
                paint();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if with(|p| p.drag.is_some()) == Some(true) {
                return LRESULT(0);
            }
            pointer_left();
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            if with(|p| p.drag.take()).flatten().is_some() {
                let _ = ReleaseCapture();
                if crate::util::track_leave_after_drag(hwnd) {
                    // Peek resumes from wherever the pointer is now.
                    with(|p| {
                        p.tracking = true;
                        peek_hover(p);
                    });
                } else {
                    // Let go outside: without this the preview stayed up.
                    pointer_left();
                }
                paint();
                return LRESULT(0);
            }
            // The app's own buttons go to the app.
            let btn = dip(lparam)
                .and_then(|(x, y)| {
                    with(|p| button_hit(p, x, y).map(|(i, id, f)| (p.cells[i].hwnd, id, f)))
                })
                .flatten();
            if let Some((target, id, flags)) = btn {
                use crate::thumbbar::{THBF_DISABLED, THBF_DISMISSONCLICK, THBF_NONINTERACTIVE};
                if msg == WM_LBUTTONUP && flags & (THBF_DISABLED | THBF_NONINTERACTIVE) == 0 {
                    crate::thumbbar::click(target, id);
                    if flags & THBF_DISMISSONCLICK != 0 {
                        hide();
                    }
                }
                return LRESULT(0);
            }
            // The audio row never switches or closes windows.
            let part = dip(lparam)
                .and_then(|(x, y)| with(|p| audio_hit(p, x, y)))
                .flatten();
            if let Some((i, part)) = part {
                if msg == WM_LBUTTONUP {
                    match part {
                        Part::Mute => {
                            with(|p| {
                                if let Some(a) = p.cells[i].audio.as_ref() {
                                    a.toggle_mute();
                                }
                            });
                            crate::bar::repaint_all();
                        }
                        Part::Play | Part::Next => {
                            let cmd = if part == Part::Play {
                                crate::media::Cmd::PlayPause
                            } else {
                                crate::media::Cmd::Next
                            };
                            let id = with(|p| p.cells[i].audio.as_ref()?.media).flatten();
                            if let Some(id) = id {
                                crate::media::command_to(id, cmd);
                            }
                        }
                        Part::Slider | Part::Row => {}
                    }
                    paint();
                }
                return LRESULT(0);
            }
            let hit = dip(lparam)
                .and_then(|(x, y)| {
                    with(|p| {
                        let i = p.cells.iter().position(|c| c.rect.contains(x, y))?;
                        let c = &p.cells[i];
                        Some((i, c.hwnd, c.close.contains(x, y)))
                    })
                })
                .flatten();
            let Some((cell, target, on_close)) = hit else {
                return LRESULT(0);
            };
            if on_close || msg == WM_MBUTTONUP {
                // With other windows left, keep the strip up without the closed one.
                let rest: Vec<HWND> = with(|p| p.shown.clone())
                    .flatten()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|h| *h != target)
                    .collect();
                let place = with(|p| {
                    end_peek(p);
                    p.btn_hover = None;
                    p.btn_tip = None;
                    (p.anchor, p.above, p.popup.theme)
                });
                match place {
                    Some((anchor, above, theme)) if !rest.is_empty() => {
                        let mut pt = crate::util::pointer();
                        let closed = Closed {
                            cell,
                            by_x: on_close,
                            x: pt.x,
                        };
                        show(rest, anchor, above, theme, Some(closed));
                        // The pointer is on another window now, without a move.
                        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                        let at = LPARAM(((pt.y as isize) << 16) | (pt.x as isize & 0xFFFF));
                        crate::util::post(hwnd, WM_MOUSEMOVE, 0, at.0);
                    }
                    _ => {
                        drop_thumb_of(target);
                        hide();
                    }
                }
                // Only now that its picture is off the strip: Windows shows a
                // window that is going away as a white one.
                crate::winlist::close(target);
            } else {
                hide();
                crate::winlist::activate(target);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let hit = dip(lparam)
                .and_then(|(x, y)| {
                    with(|p| {
                        let c = p.cells.iter().find(|c| c.rect.contains(x, y))?;
                        Some((c.hwnd, p.popup.theme))
                    })
                })
                .flatten();
            if let Some((target, theme)) = hit {
                crate::bar::window_menu(target, theme);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Frees the hidden popup's drawing buffers (see `app::schedule_trim`).
pub fn trim() {
    with(|p| p.popup.trim());
}
