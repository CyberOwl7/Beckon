//! App badges and attention requests.
//!
//! Apps mark their taskbar button with a small "overlay icon" through
//! ITaskbarList3::SetOverlayIcon: Discord shows a red dot for unread messages
//! and a red number for pings. Windows sends these to the window named by the
//! "TaskbandHWND" property of the taskbar window (class Shell_TrayWnd), which is
//! normally Explorer's task band. While Beckon replaces the taskbar it points
//! that property at its own window, keeps the icons, and draws them on the bar;
//! when it stops, Explorer's task band gets the property back.
//!
//! Windows that flash for attention (FlashWindowEx) arrive through the shell
//! hook as HSHELL_FLASH and stay marked until they are switched to.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::render::{RectF, Rgba};

/// ITaskbarList messages (as RetroBar/ManagedShell document them).
const TBL_SET_OVERLAY_ICON: u32 = WM_USER + 79;
const TBL_SET_PROGRESS_VALUE: u32 = WM_USER + 64;
const TBL_SET_PROGRESS_STATE: u32 = WM_USER + 65;
/// ITaskbarList3 progress states (TBPFLAG).
const TBPF_INDETERMINATE: u32 = 1;
const TBPF_NORMAL: u32 = 2;
const TBPF_ERROR: u32 = 4;
const TBPF_PAUSED: u32 = 8;
/// Explorer scales progress values to this.
const PROGRESS_MAX: f32 = 65534.0;
const TIMER_SPIN: usize = 2;
/// Runs while the badges on disk are older than the ones shown.
const TIMER_SAVE: usize = 3;
const SAVE_AFTER_MS: u32 = 2000;
const TBL_FIRST: u32 = WM_USER + 50;
const TBL_LAST: u32 = WM_USER + 90;
/// Thumbnail toolbar messages: add buttons, update buttons, set image list,
/// tooltip, clip (undocumented; see thumbbar.rs).
/// Our own: repaint the bars once after a burst of changes.
const WM_REPAINT: u32 = WM_APP + 1;
const TIMER_CHECK: usize = 1;
const HSHELL_FLASH: u32 = 0x8006;
const HSHELL_WINDOWACTIVATED_: u32 = 4;
const HSHELL_RUDEAPPACTIVATED_: u32 = 0x8004;
const HSHELL_WINDOWDESTROYED_: u32 = 2;

/// What the icon cache keys of badges start with.
const BADGE_KEY: u64 = 0xBAD6_0000_0000_0000;

struct Badge {
    icon: HICON,
    /// Icon cache key; also orders badges (newest wins).
    key: u64,
}

#[derive(Default)]
struct State {
    hwnd: Option<HWND>,
    shell_msg: u32,
    /// Whether the task band property points at us.
    taken: bool,
    /// The listed windows that were told their taskbar button is there.
    told: Vec<isize>,
    badges_on: bool,
    progress_on: bool,
    attention_on: bool,
    /// Progress per window: state flags and value (0..=65534).
    progress: HashMap<isize, (u32, u32)>,
    spinning: bool,
    badges: HashMap<isize, Badge>,
    flashing: Vec<isize>,
    seq: u64,
    /// Changed since they were last written down (see `badgestore`).
    unsaved: bool,
    repaint_posted: bool,
    /// The posted repaint has to work out what the bars show, not just draw.
    repaint_full: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// Applies the settings. `replacing` is true while Beckon's bars stand in for
/// the taskbar; badges are only taken from Explorer then.
pub fn apply(badges: bool, progress: bool, attention: bool, replacing: bool) {
    let take = (badges || progress) && replacing;
    let want_window = take || attention;
    if want_window && ensure_window().is_none() {
        return;
    }
    let was_taken = with(|s| {
        s.badges_on = badges && take;
        s.progress_on = progress && take;
        if !s.progress_on {
            s.progress.clear();
        }
        s.attention_on = attention;
        if !attention {
            s.flashing.clear();
        }
        s.taken
    });
    sync_spin();
    if take && !was_taken {
        take_band();
        restore_badges();
        // Ask every app to send its taskbar state again (Explorer had it).
        ask_apps_to_resend();
    } else if !take && was_taken {
        give_back_band();
        save_badges(true);
        clear_badges();
    }
    if !want_window {
        destroy_window();
    }
    request_repaint();
}

/// Gives the task band back to Explorer (Beckon is quitting).
pub fn stop() {
    if with(|s| s.taken) {
        give_back_band();
        save_badges(true);
    }
    clear_badges();
    destroy_window();
}

/// The app badge to draw for an entry with these windows: the newest one set.
pub fn overlay(windows: &[isize]) -> Option<(u64, HICON)> {
    with(|s| {
        if !s.badges_on {
            return None;
        }
        windows
            .iter()
            .filter_map(|h| s.badges.get(h))
            .max_by_key(|b| b.key)
            .map(|b| (b.key, b.icon))
    })
}

/// True when one of these windows is asking for attention.
pub fn attention(windows: &[isize]) -> bool {
    with(|s| s.attention_on && windows.iter().any(|h| s.flashing.contains(h)))
}

/// Draws the app's badge in the top-right corner of icon rect `ir`, ringed in
/// the bar's color so it stands out from the icon.
pub fn draw(p: &crate::render::Painter, ir: RectF, windows: &[isize], ring: Rgba) {
    let Some((key, icon)) = overlay(windows) else {
        return;
    };
    let d = (ir.w * 0.62).max(10.0);
    let Some(b) = crate::icons::for_hicon(key, icon, p.px(d)) else {
        return;
    };
    let br = RectF::new(ir.x + ir.w - d * 0.7, ir.y - d * 0.3, d, d);
    p.fill_round_rect(br.inset(-1.5, -1.5), d / 2.0 + 1.5, ring.with_alpha(1.0));
    p.bitmap(&b, br, 1.0);
}

/// The progress to show for an entry with these windows: state and fraction.
/// Error beats paused beats running beats unknown length.
fn progress_of(windows: &[isize]) -> Option<(u32, f32)> {
    with(|s| {
        if !s.progress_on {
            return None;
        }
        let rank = |st: u32| match st {
            TBPF_ERROR => 4,
            TBPF_PAUSED => 3,
            TBPF_NORMAL => 2,
            TBPF_INDETERMINATE => 1,
            _ => 0,
        };
        windows
            .iter()
            .filter_map(|h| s.progress.get(h))
            .filter(|(st, _)| *st != 0)
            .max_by_key(|(st, _)| rank(*st))
            .map(|(st, v)| (*st, (*v as f32 / PROGRESS_MAX).clamp(0.0, 1.0)))
    })
}

/// Behind an entry: an orange wash when it asks for attention (as Windows
/// does), and its progress (green, yellow when paused, red on error, a moving
/// stripe when the length is unknown).
pub fn draw_attention(p: &crate::render::Painter, r: RectF, windows: &[isize]) {
    if attention(windows) {
        p.fill_round_rect(r, 6.0, Rgba::hex(0xF7630C, 0.45));
    }
    let Some((state, frac)) = progress_of(windows) else {
        return;
    };
    let color = match state {
        TBPF_ERROR => Rgba::hex(0xE81123, 1.0),
        TBPF_PAUSED => Rgba::hex(0xFCE100, 1.0),
        _ => Rgba::hex(0x16C60C, 1.0),
    };
    let bar = RectF::new(r.x + 4.0, r.y + 2.0, r.w - 8.0, 3.0);
    if state == TBPF_INDETERMINATE {
        let t = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis())
            % 1400) as f32
            / 1400.0;
        let w = bar.w * 0.3;
        let x = bar.x - w + (bar.w + w) * t;
        let x0 = x.max(bar.x);
        let x1 = (x + w).min(bar.x + bar.w);
        if x1 > x0 {
            p.fill_round_rect(RectF::new(x0, bar.y, x1 - x0, bar.h), 1.5, color);
        }
    } else {
        p.fill_round_rect(r, 6.0, color.with_alpha(0.18));
        p.fill_round_rect(bar, 1.5, color.with_alpha(0.25));
        p.fill_round_rect(RectF::new(bar.x, bar.y, bar.w * frac, bar.h), 1.5, color);
    }
}

/// What the bar draws of a progress, in steps finer than a pixel of the
/// button: apps report far smaller ones.
fn drawn_step((state, value): (u32, u32)) -> (u32, u32) {
    const STEPS: u64 = 400;
    let step = value as u64 * STEPS / PROGRESS_MAX as u64;
    (state, step.min(STEPS) as u32)
}

fn set_progress(target: isize, state: Option<u32>, value: Option<u32>) {
    let changed = with(|s| {
        if !s.progress_on {
            return false;
        }
        let before = s.progress.get(&target).copied().map(drawn_step);
        let e = s.progress.entry(target).or_insert((TBPF_NORMAL, 0));
        if let Some(st) = state {
            e.0 = st;
            if st == 0 {
                s.progress.remove(&target);
            }
        }
        if let Some(v) = value {
            if let Some(e) = s.progress.get_mut(&target) {
                e.1 = v;
                if e.0 == TBPF_INDETERMINATE {
                    // As in Windows: a value ends the unknown length.
                    e.0 = TBPF_NORMAL;
                }
            }
        }
        s.progress.get(&target).copied().map(drawn_step) != before
    });
    if changed {
        sync_spin();
        // Windows and pins stay as they are: only the drawing changes.
        ask_repaint(false);
    }
}

/// Runs the repaint timer for moving stripes only while some window's
/// progress has an unknown length.
fn sync_spin() {
    let spin = with(|s| {
        let any_spin = s.progress.values().any(|(st, _)| *st == TBPF_INDETERMINATE);
        let changed = any_spin != s.spinning;
        s.spinning = any_spin;
        (changed, any_spin, s.hwnd)
    });
    if let (true, on, Some(h)) = spin {
        unsafe {
            if on {
                // 15 frames a second, and light repaints (see TIMER_SPIN).
                SetTimer(Some(h), TIMER_SPIN, 66, None);
            } else {
                let _ = KillTimer(Some(h), TIMER_SPIN);
            }
        }
    }
}

fn ensure_window() -> Option<HWND> {
    if let Some(h) = with(|s| s.hwnd) {
        return Some(h);
    }
    let hwnd = unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("BeckonTaskBand");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let h = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("Beckon task band"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()?;
        // Elevated apps must reach us too.
        for m in TBL_FIRST..=TBL_LAST {
            let _ = ChangeWindowMessageFilterEx(h, m, MSGFLT_ALLOW, None);
        }
        let shell_msg = RegisterWindowMessageW(w!("SHELLHOOK"));
        let _ = ChangeWindowMessageFilterEx(h, shell_msg, MSGFLT_ALLOW, None);
        let _ = RegisterShellHookWindow(h);
        SetTimer(Some(h), TIMER_CHECK, 5000, None);
        with(|s| s.shell_msg = shell_msg);
        h
    };
    with(|s| s.hwnd = Some(hwnd));
    Some(hwnd)
}

fn destroy_window() {
    if let Some(h) = with(|s| {
        s.spinning = false;
        s.hwnd.take()
    }) {
        unsafe {
            let _ = DeregisterShellHookWindow(h);
            let _ = KillTimer(Some(h), TIMER_CHECK);
            let _ = KillTimer(Some(h), TIMER_SPIN);
            let _ = KillTimer(Some(h), TIMER_SAVE);
            let _ = DestroyWindow(h);
        }
    }
}

fn clear_badges() {
    let old: Vec<Badge> = with(|s| s.badges.drain().map(|(_, b)| b).collect());
    for b in old {
        unsafe {
            let _ = DestroyIcon(b.icon);
            crate::icons::forget_key(b.key);
        }
    }
}

/// The badges changed: they are written down shortly, once for a burst.
fn badges_changed() {
    let start = with(|s| {
        let first = !std::mem::replace(&mut s.unsaved, true);
        s.hwnd.filter(|_| first)
    });
    if let Some(h) = start {
        unsafe {
            SetTimer(Some(h), TIMER_SAVE, SAVE_AFTER_MS, None);
        }
    }
}

/// Writes the badges down for the next Beckon. `leaving`: this one stops
/// taking them now.
fn save_badges(leaving: bool) {
    let shown: Vec<(isize, HICON)> = with(|s| {
        s.unsaved = false;
        s.badges.iter().map(|(h, b)| (*h, b.icon)).collect()
    });
    crate::badgestore::save(&shown, leaving);
}

/// Shows the badges again that were there when Beckon last stopped, if that
/// was just now. Many apps (Discord and others made with Electron) only send
/// theirs when it changes, not when a taskbar asks.
fn restore_badges() {
    if !with(|s| s.badges_on) {
        return;
    }
    for (window, icon) in crate::badgestore::load() {
        with(|s| {
            s.seq += 1;
            let key = BADGE_KEY | s.seq;
            s.badges.insert(window, Badge { icon, key });
        });
    }
}

/// Every taskbar window (Explorer's and Beckon's tray host).
fn tray_windows() -> Vec<HWND> {
    let mut out = Vec::new();
    let mut after: Option<HWND> = None;
    unsafe {
        while let Ok(h) = FindWindowExW(None, after, w!("Shell_TrayWnd"), None) {
            if h.is_invalid() {
                break;
            }
            out.push(h);
            after = Some(h);
        }
    }
    out
}

/// Explorer's own task band window inside its taskbar.
fn explorer_band(tray: HWND) -> Option<HWND> {
    unsafe extern "system" fn find(h: HWND, lp: LPARAM) -> windows::core::BOOL {
        if crate::util::class_name(h) == "MSTaskSwWClass" {
            *(lp.0 as *mut isize) = h.0 as isize;
            return false.into();
        }
        true.into()
    }
    let mut found: isize = 0;
    unsafe {
        let _ = EnumChildWindows(
            Some(tray),
            Some(find),
            LPARAM(&mut found as *mut isize as isize),
        );
    }
    (found != 0).then(|| crate::util::isize_to_hwnd(found))
}

/// Points every taskbar window's task band property at our window.
fn take_band() {
    let Some(ours) = with(|s| s.hwnd) else { return };
    for t in tray_windows() {
        unsafe {
            if GetPropW(t, w!("TaskbandHWND")).0 != ours.0 {
                let _ = SetPropW(t, w!("TaskbandHWND"), Some(HANDLE(ours.0)));
            }
        }
    }
    with(|s| s.taken = true);
    tracing::info!("app badges: task band taken over");
}

/// Gives Explorer's taskbar its own task band back.
fn give_back_band() {
    let me = std::process::id();
    for t in tray_windows() {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(t, Some(&mut pid));
            if pid != me {
                if let Some(band) = explorer_band(t) {
                    let _ = SetPropW(t, w!("TaskbandHWND"), Some(HANDLE(band.0)));
                    continue;
                }
            }
            let _ = RemovePropW(t, w!("TaskbandHWND"));
        }
    }
    with(|s| s.taken = false);
    tracing::info!("app badges: task band given back");
}

fn ask_apps_to_resend() {
    with(|s| s.told.clear());
    tell_buttons_created();
}

/// Called when windows changed. Apps wait for the taskbar to say that a
/// window's button is there before they set a badge, progress or preview
/// buttons. As the shell there is no Explorer to tell windows opened later.
pub fn windows_changed() {
    if crate::shell::active() && with(|s| s.taken) {
        tell_buttons_created();
    }
}

/// Sends TaskbarButtonCreated to the listed windows that didn't get it yet.
fn tell_buttons_created() {
    let now = crate::winlist::handles();
    let new = with(|s| newly_listed(&mut s.told, now));
    if new.is_empty() {
        return;
    }
    unsafe {
        let msg = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if msg == 0 {
            return;
        }
        for h in new {
            let h = crate::util::isize_to_hwnd(h);
            let _ = SendNotifyMessageW(h, msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Makes `told` the windows listed `now`, and returns those that are new. One
/// that comes back from the tray gets a new button, so it counts as new.
fn newly_listed(told: &mut Vec<isize>, now: Vec<isize>) -> Vec<isize> {
    let new = now.iter().copied().filter(|h| !told.contains(h)).collect();
    *told = now;
    new
}

fn request_repaint() {
    ask_repaint(true);
}

/// Repaints shortly, once for a burst. `full`: the bars work out anew what
/// they show, instead of only drawing it again.
fn ask_repaint(full: bool) {
    let post = with(|s| {
        s.repaint_full |= full;
        let p = !s.repaint_posted && s.hwnd.is_some();
        if p {
            s.repaint_posted = true;
        }
        s.hwnd.filter(|_| p)
    });
    if let Some(h) = post {
        unsafe {
            let _ = PostMessageW(Some(h), WM_REPAINT, WPARAM(0), LPARAM(0));
        }
    }
}

fn set_overlay(target: isize, icon: HICON) {
    // Progress alone also takes the band: then overlays arrive but aren't kept.
    if !with(|s| s.badges_on) {
        return;
    }
    let copy = if icon.is_invalid() {
        None
    } else {
        unsafe { CopyIcon(icon).ok() }
    };
    let old = with(|s| {
        if !s.badges_on {
            return None;
        }
        match copy {
            Some(c) => {
                s.seq += 1;
                let key = BADGE_KEY | s.seq;
                s.badges.insert(target, Badge { icon: c, key })
            }
            None => s.badges.remove(&target),
        }
    });
    if !icon.is_invalid() || old.is_some() {
        badges_changed();
    }
    if let Some(b) = old {
        unsafe {
            let _ = DestroyIcon(b.icon);
            crate::icons::forget_key(b.key);
        }
    }
    request_repaint();
}

/// Drops state of closed windows and re-takes the band if Explorer reset it.
fn check() {
    crate::thumbbar::prune();
    let gone: Vec<Badge> = with(|s| {
        s.flashing
            .retain(|h| unsafe { IsWindow(Some(crate::util::isize_to_hwnd(*h))).as_bool() });
        s.progress
            .retain(|h, _| unsafe { IsWindow(Some(crate::util::isize_to_hwnd(*h))).as_bool() });
        let dead: Vec<isize> = s
            .badges
            .keys()
            .copied()
            .filter(|h| !unsafe { IsWindow(Some(crate::util::isize_to_hwnd(*h))).as_bool() })
            .collect();
        dead.iter().filter_map(|h| s.badges.remove(h)).collect()
    });
    sync_spin();
    // As the shell nothing competes for the taskbar's role, so the check is
    // only housekeeping: rarer, unless a progress stripe is running (a
    // closed window must stop it soon).
    if let Some((h, spinning)) = with(|s| s.hwnd.map(|h| (h, s.spinning))) {
        let ms = if crate::shell::active() && !spinning {
            30_000
        } else {
            5000
        };
        unsafe {
            SetTimer(Some(h), TIMER_CHECK, ms, None);
        }
    }
    let changed = !gone.is_empty();
    for b in gone {
        unsafe {
            let _ = DestroyIcon(b.icon);
            crate::icons::forget_key(b.key);
        }
    }
    if let (true, Some(ours)) = with(|s| (s.taken, s.hwnd)) {
        let lost = tray_windows()
            .into_iter()
            .any(|t| unsafe { GetPropW(t, w!("TaskbandHWND")).0 != ours.0 });
        if lost {
            take_band();
            ask_apps_to_resend();
        }
    }
    if changed {
        badges_changed();
        request_repaint();
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shell_msg = with(|s| s.shell_msg);
    match msg {
        TBL_SET_PROGRESS_VALUE => {
            set_progress(wparam.0 as isize, None, Some(lparam.0 as u32));
            LRESULT(0)
        }
        TBL_SET_PROGRESS_STATE => {
            set_progress(wparam.0 as isize, Some(lparam.0 as u32), None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SPIN => {
            // Only the stripes move: the bars keep what they worked out for
            // their last full paint (hidden bars are skipped altogether).
            crate::bar::repaint_all_light();
            LRESULT(0)
        }
        TBL_SET_OVERLAY_ICON => {
            set_overlay(wparam.0 as isize, HICON(lparam.0 as *mut _));
            LRESULT(0)
        }
        m if crate::thumbbar::handle(m, wparam, lparam) => LRESULT(0),
        m if (TBL_FIRST..=TBL_LAST).contains(&m) => LRESULT(0),
        WM_REPAINT => {
            let full = with(|s| {
                s.repaint_posted = false;
                std::mem::take(&mut s.repaint_full)
            });
            if full {
                crate::bar::repaint_all();
            } else {
                crate::bar::repaint_all_light();
            }
            crate::menu::repaint_if_visible();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CHECK => {
            let _probe = crate::stats::probe("badges check");
            check();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SAVE => {
            let _ = KillTimer(Some(hwnd), TIMER_SAVE);
            save_badges(false);
            LRESULT(0)
        }
        m if m != 0 && m == shell_msg => {
            let code = (wparam.0 & 0xFFFF_FFFF) as u32;
            let target = lparam.0;
            let changed = with(|s| {
                if !s.attention_on {
                    return false;
                }
                match code {
                    HSHELL_FLASH => {
                        let fg = GetForegroundWindow().0 as isize;
                        if target != fg && !s.flashing.contains(&target) {
                            s.flashing.push(target);
                            return true;
                        }
                        false
                    }
                    HSHELL_WINDOWACTIVATED_
                    | HSHELL_RUDEAPPACTIVATED_
                    | HSHELL_WINDOWDESTROYED_ => {
                        let before = s.flashing.len();
                        s.flashing.retain(|h| *h != target);
                        before != s.flashing.len()
                    }
                    _ => false,
                }
            });
            if code == HSHELL_WINDOWDESTROYED_ {
                crate::thumbbar::forget(target);
                if with(|s| s.progress.remove(&target)).is_some() {
                    sync_spin();
                    request_repaint();
                }
                if let Some(b) = with(|s| s.badges.remove(&target)) {
                    let _ = DestroyIcon(b.icon);
                    crate::icons::forget_key(b.key);
                    badges_changed();
                    request_repaint();
                }
            }
            if changed {
                request_repaint();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::{drawn_step, newly_listed};

    #[test]
    fn progress_repaints_only_for_a_visible_step() {
        assert_eq!(drawn_step((2, 1000)), drawn_step((2, 1050)));
        assert_ne!(drawn_step((2, 1000)), drawn_step((2, 1200)));
        assert_ne!(drawn_step((2, 1000)), drawn_step((4, 1000)));
        assert_eq!(drawn_step((2, u32::MAX)), drawn_step((2, 65534)));
    }

    #[test]
    fn each_window_is_told_once_per_button() {
        let mut told = Vec::new();
        assert_eq!(newly_listed(&mut told, vec![1, 2]), [1, 2]);
        assert!(newly_listed(&mut told, vec![1, 2]).is_empty());
        assert_eq!(newly_listed(&mut told, vec![2, 3]), [3]);
        // Back from the tray: a new button.
        assert_eq!(newly_listed(&mut told, vec![1, 2, 3]), [1]);
    }
}
