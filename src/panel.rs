//! What Beckon's panels and pop-ups share: how their windows look, and how
//! they come up and go away.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DwmUnregisterThumbnail,
    DwmUpdateThumbnailProperties, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_BORDER_COLOR,
    DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT, DWMWA_COLOR_NONE, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWMWINDOWATTRIBUTE, DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowRect, IsWindowVisible, KillTimer, SetTimer,
    ShowWindow, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWNOACTIVATE, WA_INACTIVE, WINDOW_EX_STYLE,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::anim::{self, Curve};
use crate::render::{Motion, Rgba};

/// How far a panel rises into place, in DIPs.
const RISE: f32 = 10.0;
/// The timer that hides a window once it has faded out. Panels number their
/// own timers from 1.
const TIMER_GONE: usize = 0xBEC0;

thread_local! {
    /// Whether panels show the backdrop, as of the last `dress`.
    static SEE_THROUGH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn see_through() -> bool {
    SEE_THROUGH.with(|c| c.get())
}

pub(crate) fn set<T>(hwnd: HWND, what: DWMWINDOWATTRIBUTE, v: T) {
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            what,
            &v as *const _ as *const _,
            std::mem::size_of::<T>() as u32,
        );
    }
}

/// The colours of the frame Windows draws around the window.
pub fn dark_frame(hwnd: HWND, dark: bool) {
    set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, BOOL::from(dark));
    // The black theme goes up into the title bar.
    let caption = if crate::theme::is_black() {
        0
    } else {
        DWMWA_COLOR_DEFAULT
    };
    set(hwnd, DWMWA_CAPTION_COLOR, caption);
}

/// Rounded corners, and no border: Windows draws its own on the window, where
/// it would stand empty while the panel fades in. Panels draw their outline.
pub fn round(hwnd: HWND) {
    set(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
    set(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
}

/// The screen point at the top centre of `r` in a window, for what opens
/// above it.
pub fn top_center(hwnd: HWND, r: crate::render::RectF, scale: f32) -> POINT {
    let mut wr = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
    POINT {
        x: wr.left + ((r.x + r.w / 2.0) * scale) as i32,
        y: wr.top + (r.y * scale) as i32,
    }
}

/// Creates the hidden window of a list or menu; false `focus` keeps it from
/// ever taking the focus.
pub fn list_window(class: &str, focus: bool, at: POINT, (w, h): (i32, i32)) -> Option<HWND> {
    let ex = if focus {
        WINDOW_EX_STYLE(0)
    } else {
        WS_EX_NOACTIVATE
    };
    unsafe {
        CreateWindowExW(
            ex | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOREDIRECTIONBITMAP,
            &windows::core::HSTRING::from(class),
            windows::core::w!("Beckon"),
            WS_POPUP,
            at.x,
            at.y,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        )
        .ok()
    }
}

/// The look of a panel that takes the focus: like `round`, with the Windows 11
/// acrylic backdrop behind it when things are see-through. Without it Windows
/// would still fill the window, with a plain colour that can't fade or move,
/// so then the panel is drawn solid (`fill`). Call it before each opening.
pub fn dress(hwnd: HWND) {
    round(hwnd);
    SEE_THROUGH.with(|c| c.set(crate::theme::see_through()));
    let (margin, backdrop) = if see_through() {
        (-1, DWMSBT_TRANSIENTWINDOW)
    } else {
        (0, DWMSBT_NONE)
    };
    let margins = MARGINS {
        cxLeftWidth: margin,
        cxRightWidth: margin,
        cyTopHeight: margin,
        cyBottomHeight: margin,
    };
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
    set(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, backdrop);
}

/// The colour to fill a panel with: `c` over the backdrop, or without one the
/// solid colour that comes to the same.
pub fn fill(c: Rgba, dark: bool) -> Rgba {
    if see_through() {
        return c;
    }
    let under = Rgba::hex(if dark { 0x2C2C2C } else { 0xF9F9F9 }, 1.0);
    let mix = |over: f32, under: f32| over * c.3 + under * (1.0 - c.3);
    Rgba(mix(c.0, under.0), mix(c.1, under.1), mix(c.2, under.2), 1.0)
}

/// `rise` for a window dressed by `dress`: the backdrop can't move, so a panel
/// on one only fades.
pub fn rise_dressed(hwnd: HWND, from_y: i32, dpi: u32) -> f32 {
    if see_through() {
        return 0.0;
    }
    rise(hwnd, from_y, dpi)
}

/// How far something that always comes up from below moves, in pixels.
pub fn rise_up(scale: f32) -> f32 {
    (RISE * scale).round()
}

/// Which way a panel at `hwnd` comes from, in pixels: it moves away from what
/// it opened from, at height `from_y`.
pub fn rise(hwnd: HWND, from_y: i32, dpi: u32) -> f32 {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    let up = (r.top + r.bottom) / 2 < from_y;
    let px = rise_up(dpi as f32 / 96.0);
    if up {
        px
    } else {
        -px
    }
}

/// Shows a window that is already drawn: it fades in over `ms` and moves
/// `rise` pixels up into place. One that is up already stays as it is, one on
/// its way out fades back in.
pub fn show(hwnd: HWND, cmd: SHOW_WINDOW_CMD, motion: Option<Motion>, rise: f32, ms: u32) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_GONE);
    }
    crate::trail::panel(hwnd, true);
    let was_up = unsafe { IsWindowVisible(hwnd) }.as_bool();
    let rise = if was_up { 0.0 } else { rise };
    let motion = motion.filter(|m| !was_up || m.leaving()).filter(|m| {
        if !anim::enabled() {
            m.set(1.0, 0.0);
            return false;
        }
        if !was_up {
            // Out of sight first: the window must not flash up in full.
            m.away();
        }
        true
    });
    unsafe {
        let _ = ShowWindow(hwnd, cmd);
    }
    if let Some(m) = motion {
        m.enter(rise, ms);
    }
}

/// Shows something that comes up from below and leaves the focus where it is.
pub fn come_up(hwnd: HWND, motion: Option<Motion>, scale: f32, ms: u32) {
    show(hwnd, SW_SHOWNOACTIVATE, motion, rise_up(scale), ms);
}

/// Brings a panel to the front and gives it the keyboard.
pub fn focus(hwnd: HWND) {
    crate::winlist::activate(hwnd);
    let _ = unsafe { SetFocus(Some(hwnd)) };
}

/// On WM_ACTIVATE of a panel up since `opened`: whether it lost the focus to a
/// click elsewhere, which closes it. Focus can bounce while the panel is being
/// brought to the front; then it posts `again` to itself, for `focus`.
pub fn clicked_away(hwnd: HWND, wparam: WPARAM, opened: Option<u64>, again: u32) -> bool {
    let Some(opened) = opened else { return false };
    // A menu of ours hands the focus back.
    if (wparam.0 & 0xFFFF) as u32 != WA_INACTIVE || crate::popup::is_open() {
        return false;
    }
    let settling = crate::util::now_ms().saturating_sub(opened) < 400;
    if settling {
        crate::util::post(hwnd, again, 0, 0);
    }
    !settling
}

/// Destroys the window of a list or menu that opens anew each time.
pub fn close(hwnd: HWND) {
    crate::trail::panel(hwnd, false);
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Where a list `w` wide goes that opens beside the row `r`: `gap` to its
/// right, or to its left if it would reach past `right`.
pub fn beside(r: &RECT, gap: i32, w: i32, right: i32) -> i32 {
    if r.right + gap + w <= right {
        r.right + gap
    } else {
        r.left - gap - w
    }
}

/// Hides a window at once.
pub fn hide(hwnd: HWND, motion: Option<Motion>) {
    crate::trail::panel(hwnd, false);
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_GONE);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    if let Some(m) = motion {
        m.rest();
    }
}

/// Fades a window out, then hides it. Only for windows without the focus:
/// one that has it should give it back at once.
pub fn leave(hwnd: HWND, motion: Option<Motion>, ms: u32) {
    unsafe {
        match motion {
            Some(m) if anim::enabled() && IsWindowVisible(hwnd).as_bool() => {
                if m.leaving() {
                    return;
                }
                m.fade_out(ms);
                SetTimer(Some(hwnd), TIMER_GONE, ms + 20, Some(gone));
            }
            motion => hide(hwnd, motion),
        }
    }
}

/// Live window pictures (DWM thumbnails) on a panel. Windows draws them over
/// the panel's own drawing, so they have to be faded along with it.
#[derive(Default)]
pub struct Pictures {
    fade: Option<anim::Run>,
    /// Pictures of a panel that is fading out.
    leaving: Vec<isize>,
}

impl Pictures {
    /// The panel is about to come up, or to show other pictures: call it
    /// before giving them `opacity`. They fade in over `ms`, from where the
    /// last ones were if the panel is still up.
    pub fn enter(&mut self, hwnd: HWND, ms: u32) {
        let up = unsafe { IsWindowVisible(hwnd) }.as_bool();
        let from = if up { self.now() } else { 0.0 };
        self.drop_leaving();
        self.fade = None;
        if from < 1.0 && anim::enabled() {
            self.fade = Some(anim::Run::new(from, 1.0, ms, Curve::Out));
            anim::next_frame(hwnd);
        }
    }

    /// The panel fades out over `ms` with these pictures on it.
    pub fn leave(&mut self, hwnd: HWND, thumbs: Vec<isize>, ms: u32) {
        let from = self.now();
        self.leaving.extend(thumbs);
        if anim::enabled() && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            self.fade = Some(anim::Run::new(from, 0.0, ms, Curve::Out));
            anim::next_frame(hwnd);
        } else {
            self.fade = None;
            self.drop_leaving();
        }
    }

    fn now(&self) -> f32 {
        self.fade.map_or(1.0, |r| r.now())
    }

    /// How opaque the pictures are now, as Windows counts it.
    pub fn opacity(&self) -> u8 {
        (self.now() * 255.0).round() as u8
    }

    /// On WM_FRAME, with the pictures of the panel if it is up.
    pub fn frame(&mut self, hwnd: HWND, thumbs: impl Iterator<Item = isize>) {
        let Some(run) = self.fade else { return };
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_OPACITY,
            opacity: self.opacity(),
            ..Default::default()
        };
        for t in thumbs
            .chain(self.leaving.iter().copied())
            .filter(|t| *t != 0)
        {
            let _ = unsafe { DwmUpdateThumbnailProperties(t, &props) };
        }
        if run.done() {
            self.fade = None;
            self.drop_leaving();
        } else {
            anim::next_frame(hwnd);
        }
    }

    fn drop_leaving(&mut self) {
        for t in self.leaving.drain(..).filter(|t| *t != 0) {
            unsafe {
                let _ = DwmUnregisterThumbnail(t);
            }
        }
    }
}

unsafe extern "system" fn gone(hwnd: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(Some(hwnd), id);
    let _ = ShowWindow(hwnd, SW_HIDE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panel_without_a_backdrop_is_solid() {
        let c = fill(Rgba::hex(0x202020, 0.5), true);
        assert_eq!(c.3, 1.0);
        // Halfway between the panel's colour and what Windows puts behind it.
        let want = (0x20 + 0x2C) as f32 / 2.0 / 255.0;
        assert!((c.0 - want).abs() < 0.001 && (c.2 - want).abs() < 0.001);
        // A solid colour stays what it was.
        let white = fill(Rgba::hex(0xFFFFFF, 1.0), false);
        assert_eq!((white.0, white.3), (1.0, 1.0));
    }

    #[test]
    fn pictures_go_on_from_where_they_were() {
        let mut p = Pictures::default();
        assert_eq!(p.opacity(), 255);
        p.fade = Some(anim::Run::new(0.4, 0.4, 0, Curve::Out));
        assert_eq!(p.opacity(), 102);
        // A panel that is hidden starts from nothing.
        p.enter(HWND::default(), 60_000);
        assert!(p.opacity() < 20);
        // With no window to fade on they go at once.
        p.leave(HWND::default(), vec![0], 100);
        assert!(p.leaving.is_empty() && p.fade.is_none());
    }
}
