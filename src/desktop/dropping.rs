//! Dropping on the desktop: icons dragged to another place, onto a folder,
//! program or the Recycle Bin, and files dragged in from other programs. The
//! icon view leaves this to its host. What happens to files is up to Windows'
//! own targets (the folder, the program...), asked for the icon under the
//! pointer; only moving icons around is done here. So is the menu for our own
//! icons dropped with the right button: Windows' "Move here" would move the
//! files to the folder they are in.

use std::cell::{Cell, RefCell};

use windows::core::{implement, w, Ref};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, POINTL, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, DROPEFFECT, DROPEFFECT_COPY,
    DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, MK_ALT,
};
use windows::Win32::System::SystemServices::{
    MK_CONTROL, MK_LBUTTON, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Controls::{
    LVHITTESTINFO, LVHT_ONITEMICON, LVHT_ONITEMLABEL, LVIS_DROPHILITED, LVIS_SELECTED, LVITEMW,
    LVM_GETITEMSTATE, LVM_HITTEST, LVM_SETITEMSTATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper, SHGetDesktopFolder};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, SendMessageW, SetForegroundWindow,
    SetMenuDefaultItem, TrackPopupMenu, MF_SEPARATOR, MF_STRING, TPM_RETURNCMD, TPM_RIGHTBUTTON,
};

use super::icons;
use crate::util;

thread_local! {
    /// Where the mouse grabbed our own icons (in the list), while they are dragged.
    static GRABBED: Cell<Option<POINT>> = const { Cell::new(None) };
    /// Windows' view is busy with that drag.
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// A drag is over the desktop, and one was since the last grab.
    static OVER: Cell<bool> = const { Cell::new(false) };
    static ENTERED: Cell<bool> = const { Cell::new(false) };
    /// That drag. Never borrowed while calling out: that can come back here.
    static DRAG: RefCell<Drag> = RefCell::default();
    /// Draws the picture of what is dragged.
    static HELPER: Option<IDropTargetHelper> =
        unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) }.ok();
}

/// Our own icons start being dragged; `drag` runs until they are dropped.
pub fn from_here<R>(at: POINT, drag: impl FnOnce() -> R) -> R {
    GRABBED.set(Some(at));
    ENTERED.set(false);
    BUSY.set(true);
    let r = drag();
    BUSY.set(false);
    // Should `drag` only have started it, it goes on while a button is held.
    let held = |key: u16| unsafe { GetAsyncKeyState(key.into()) } < 0;
    if ENTERED.get() || !(held(VK_LBUTTON.0) || held(VK_RBUTTON.0)) {
        GRABBED.set(None);
    }
    r
}

/// Whether something is being dragged from or over the desktop.
pub fn dragging() -> bool {
    OVER.get() || BUSY.get()
}

/// Accepts drops on the icon list `list`.
pub fn accept(desktop: HWND, list: HWND) {
    let target: IDropTarget = Target {
        desktop: util::hwnd_to_isize(desktop),
        list: util::hwnd_to_isize(list),
    }
    .into();
    unsafe {
        // Should Windows have put one here, it is the one that refuses drops.
        let _ = RevokeDragDrop(list);
        if let Err(e) = RegisterDragDrop(list, &target) {
            tracing::error!("nothing can be dropped on the desktop: {e}");
        }
    }
}

pub fn refuse(list: HWND) {
    unsafe {
        let _ = RevokeDragDrop(list);
    }
    GRABBED.set(None);
    OVER.set(false);
}

/// What a drop here would do.
#[derive(Clone)]
enum Under {
    /// Our own icons, dragged to another place.
    Place,
    /// The target of the icon under the pointer, or else of the desktop folder.
    Files { icon: bool, target: IDropTarget },
    /// Nothing takes this.
    Nothing,
}

/// What to do with our own icons, dropped with the right button.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Choice {
    Copy = 1,
    Move,
    Link,
    /// Windows' own menu, where other programs add entries.
    More,
}

impl Choice {
    fn from_id(id: i32) -> Option<Choice> {
        [Choice::Copy, Choice::Move, Choice::Link, Choice::More]
            .into_iter()
            .find(|c| *c as i32 == id)
    }

    /// The keys that ask Windows' targets for this without a menu.
    fn keys(self) -> Option<MODIFIERKEYS_FLAGS> {
        match self {
            Choice::Copy => Some(MK_CONTROL),
            Choice::Link => Some(MK_CONTROL | MK_SHIFT),
            Choice::Move | Choice::More => None,
        }
    }
}

/// Asks what to do with the dropped icons. None: nothing.
fn ask(desktop: HWND, at: &POINTL) -> Option<Choice> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (choice, text) in [
            (Choice::Copy, w!("&Copy here")),
            (Choice::Move, w!("&Move here")),
            (Choice::Link, w!("Create &shortcuts here")),
        ] {
            let _ = AppendMenuW(menu, MF_STRING, choice as usize, text);
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            Choice::More as usize,
            w!("More &options..."),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 0, w!("Cancel"));
        let _ = SetMenuDefaultItem(menu, Choice::Move as u32, 0);
        let _ = SetForegroundWindow(desktop);
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        let id = TrackPopupMenu(menu, flags, at.x, at.y, None, desktop, None);
        let _ = DestroyMenu(menu);
        Choice::from_id(id.0)
    }
}

#[derive(Default, Clone)]
struct Drag {
    data: Option<IDataObject>,
    /// With the right button: Windows asks what to do.
    right: bool,
    /// The icon under the pointer, whether our icons would just move, and what
    /// follows from both.
    over: Option<(Option<i32>, bool, Under)>,
}

#[implement(IDropTarget)]
struct Target {
    /// Windows (HWNDs): the desktop, and the icon list in it.
    desktop: isize,
    list: isize,
}

fn helper() -> Option<IDropTargetHelper> {
    HELPER.with(Clone::clone)
}

/// The drag is over; gives what it was.
fn end() -> Drag {
    OVER.set(false);
    DRAG.take()
}

/// Whether dropping our own icons just moves them. Ctrl, Alt, Shift and the
/// right button ask for a copy, a link or a menu instead.
fn only_moves(keys: MODIFIERKEYS_FLAGS, right: bool) -> bool {
    !right && keys.0 & (MK_CONTROL.0 | MK_SHIFT.0 | MK_ALT) == 0
}

/// Any effect the source allows, so that Windows shows that it can be dropped.
fn some_effect(allowed: DROPEFFECT) -> DROPEFFECT {
    [DROPEFFECT_MOVE, DROPEFFECT_COPY, DROPEFFECT_LINK]
        .into_iter()
        .find(|e| allowed.0 & e.0 != 0)
        .unwrap_or(DROPEFFECT_NONE)
}

impl Target {
    fn list(&self) -> HWND {
        util::isize_to_hwnd(self.list)
    }

    fn in_list(&self, pt: &POINTL) -> POINT {
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe {
            let _ = ScreenToClient(self.list(), &mut p);
        }
        p
    }

    fn icon_at(&self, pt: &POINTL) -> Option<i32> {
        let mut hit = LVHITTESTINFO {
            pt: self.in_list(pt),
            ..Default::default()
        };
        let i = unsafe {
            SendMessageW(
                self.list(),
                LVM_HITTEST,
                None,
                Some(LPARAM(&mut hit as *mut _ as isize)),
            )
        }
        .0 as i32;
        (i >= 0 && hit.flags.0 & (LVHT_ONITEMICON.0 | LVHT_ONITEMLABEL.0) != 0).then_some(i)
    }

    fn selected(&self, icon: i32) -> bool {
        let r = unsafe {
            SendMessageW(
                self.list(),
                LVM_GETITEMSTATE,
                Some(WPARAM(icon as usize)),
                Some(LPARAM(LVIS_SELECTED.0 as isize)),
            )
        };
        r.0 as u32 & LVIS_SELECTED.0 != 0
    }

    fn highlight(&self, icon: Option<i32>, on: bool) {
        let Some(icon) = icon else { return };
        let mut item = LVITEMW {
            state: if on {
                LVIS_DROPHILITED
            } else {
                Default::default()
            },
            stateMask: LVIS_DROPHILITED,
            ..Default::default()
        };
        unsafe {
            SendMessageW(
                self.list(),
                LVM_SETITEMSTATE,
                Some(WPARAM(icon as usize)),
                Some(LPARAM(&mut item as *mut _ as isize)),
            );
        }
    }

    /// Our own icons, grabbed at `from`, were dropped at `pt`. The effect of
    /// the drop stays "none", as nothing happened to the files: a source told
    /// of a move would delete them.
    fn shift(&self, from: Option<POINT>, pt: &POINTL) {
        let Some(from) = from else { return };
        let to = self.in_list(pt);
        let desktop = util::isize_to_hwnd(self.desktop);
        icons::shift(desktop, to.x - from.x, to.y - from.y);
    }

    /// The target for `icon`, or for empty space.
    fn files(&self, icon: Option<i32>) -> Option<IDropTarget> {
        let desktop = util::isize_to_hwnd(self.desktop);
        unsafe {
            let folder = SHGetDesktopFolder().ok()?;
            match icon {
                Some(i) => {
                    let id = icons::id_of(i)?;
                    folder.GetUIObjectOf(desktop, &[id.get()], None).ok()
                }
                None => folder.CreateViewObject(desktop).ok(),
            }
        }
    }

    /// Looks at what is under the pointer and asks it what it would do. On the
    /// way in `effect` is what the source allows.
    fn moved(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: &mut DROPEFFECT) {
        let allowed = *effect;
        let Drag { data, right, over } = DRAG.with_borrow(Drag::clone);
        let ours = GRABBED.get().is_some();
        // Dragged icons can't be dropped on themselves: that is a small move.
        let icon = self.icon_at(pt).filter(|i| !(ours && self.selected(*i)));
        let moves = ours && only_moves(keys, right);

        let (under, new) = match over {
            Some((i, m, under)) if (i, m) == (icon, moves) => (under, false),
            _ => {
                self.leave();
                (self.under(icon, moves), true)
            }
        };
        match &under {
            Under::Place => *effect = some_effect(allowed),
            Under::Nothing => *effect = DROPEFFECT_NONE,
            Under::Files { target, .. } => {
                let r = unsafe {
                    if new {
                        target.DragEnter(data.as_ref(), keys, *pt, effect)
                    } else {
                        target.DragOver(keys, *pt, effect)
                    }
                };
                if r.is_err() {
                    *effect = DROPEFFECT_NONE;
                }
            }
        }
        if new {
            if matches!(under, Under::Files { icon: true, .. }) && *effect != DROPEFFECT_NONE {
                self.highlight(icon, true);
            }
            DRAG.with_borrow_mut(|d| d.over = Some((icon, moves, under)));
        }
    }

    /// What a drop on `icon` (or on empty space) would do. An icon that takes
    /// nothing counts as the space around it.
    fn under(&self, icon: Option<i32>, moves: bool) -> Under {
        if let Some(target) = icon.and_then(|i| self.files(Some(i))) {
            return Under::Files { icon: true, target };
        }
        if moves {
            return Under::Place;
        }
        self.files(None)
            .map_or(Under::Nothing, |target| Under::Files {
                icon: false,
                target,
            })
    }

    /// Forgets what the pointer was over.
    fn leave(&self) {
        let old = DRAG.with_borrow_mut(|d| d.over.take());
        let Some((icon, _, under)) = old else { return };
        self.highlight(icon, false);
        if let Under::Files { target, .. } = under {
            unsafe {
                let _ = target.DragLeave();
            }
        }
    }
}

type Done = windows::core::Result<()>;

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Done {
        let effect = unsafe { &mut *effect };
        OVER.set(true);
        ENTERED.set(true);
        let drag = Drag {
            data: data.cloned(),
            over: None,
            right: keys.contains(MK_RBUTTON),
        };
        DRAG.set(drag);
        self.moved(keys, pt, effect);
        if let Some(h) = helper() {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = h.DragEnter(self.list(), data.as_ref(), &p, *effect);
            }
        }
        Ok(())
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Done {
        let effect = unsafe { &mut *effect };
        self.moved(keys, pt, effect);
        if let Some(h) = helper() {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = h.DragOver(&p, *effect);
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> Done {
        self.leave();
        end();
        if let Some(h) = helper() {
            unsafe {
                let _ = h.DragLeave();
            }
        }
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Done {
        let effect = unsafe { &mut *effect };
        let allowed = *effect;
        // Not asked again what it would do: `keys` no longer has the button,
        // and Windows' targets go by the last one they saw.
        if let Some(h) = helper() {
            let p = POINT { x: pt.x, y: pt.y };
            unsafe {
                let _ = h.Drop(data.as_ref(), &p, some_effect(allowed));
            }
        }
        let grabbed = GRABBED.take();
        let Drag { over, right, .. } = end();
        let desktop = util::isize_to_hwnd(self.desktop);
        *effect = DROPEFFECT_NONE;
        let Some((icon, _, under)) = over else {
            return Ok(());
        };
        self.highlight(icon, false);
        match under {
            Under::Place => {
                self.shift(grabbed, pt);
                Ok(())
            }
            Under::Files { icon, mut target } => {
                let mut keys = keys;
                if !icon && right && grabbed.is_some() {
                    let choice = ask(desktop, pt);
                    if choice != Some(Choice::More) {
                        unsafe {
                            let _ = target.DragLeave();
                        }
                    }
                    let Some(choice) = choice else {
                        return Ok(());
                    };
                    if choice == Choice::Move {
                        self.shift(grabbed, pt);
                        return Ok(());
                    }
                    if let Some(with) = choice.keys() {
                        // As if dragged with these keys and the left button.
                        let Some(new) = self.files(None) else {
                            return Ok(());
                        };
                        target = new;
                        keys = with;
                        let mut would = allowed;
                        unsafe {
                            target.DragEnter(data.as_ref(), with | MK_LBUTTON, *pt, &mut would)?;
                        }
                    }
                }
                if !icon {
                    icons::expect_at(POINT { x: pt.x, y: pt.y }, grabbed.is_some());
                }
                *effect = allowed;
                let r = unsafe { target.Drop(data.as_ref(), keys, *pt, effect) };
                icons::sync_soon(desktop);
                r
            }
            Under::Nothing => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_the_right_button_ask_for_more_than_a_move() {
        assert!(only_moves(MODIFIERKEYS_FLAGS(1), false));
        assert!(!only_moves(MODIFIERKEYS_FLAGS(1), true));
        assert!(!only_moves(MK_CONTROL, false));
        assert!(!only_moves(MK_SHIFT, false));
        assert!(!only_moves(MODIFIERKEYS_FLAGS(MK_ALT), false));
    }

    #[test]
    fn the_menu_gives_what_was_chosen() {
        for c in [Choice::Copy, Choice::Move, Choice::Link, Choice::More] {
            assert_eq!(Choice::from_id(c as i32), Some(c));
        }
        assert_eq!(Choice::from_id(0), None);
        assert!(Choice::Move.keys().is_none());
    }

    #[test]
    fn the_effect_is_one_the_source_allows() {
        assert_eq!(some_effect(DROPEFFECT(7)), DROPEFFECT_MOVE);
        assert_eq!(some_effect(DROPEFFECT_LINK), DROPEFFECT_LINK);
        assert_eq!(some_effect(DROPEFFECT_NONE), DROPEFFECT_NONE);
    }
}
