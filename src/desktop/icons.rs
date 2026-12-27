//! The desktop's icons: Windows' own view of the desktop folder, hosted in the
//! desktop window the way Explorer hosts it. Opening, renaming, dragging and
//! the file menus are Windows' own; Beckon keeps the icons' places and does
//! what Explorer does for its view: `contents` says which icons there are,
//! `dropping` takes what is dropped.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use windows::core::{implement, w, Interface, Ref, BOOL, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    E_NOINTERFACE, E_NOTIMPL, E_POINTER, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, S_FALSE,
    WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    InvalidateRect, RedrawWindow, HDC, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
};
use windows::Win32::System::Com::{IServiceProvider, IServiceProvider_Impl};
use windows::Win32::System::Ole::{IOleWindow_Impl, OLEMENUGROUPWIDTHS};
use windows::Win32::UI::Controls::{
    CLR_NONE, LVM_SETBKCOLOR, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR, LVM_SETWORKAREAS,
    LVN_BEGINDRAG, LVN_BEGINRDRAG, NMHDR, NMLISTVIEW, TBBUTTON,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use windows_core::IUnknownImpl;

use super::contents::{self, FolderWatch, Id};
use super::dropping;
use super::window::KeyWatch;
use crate::util;

/// Puts icons where they were, until Windows has listed them all.
pub const TIMER_PLACE: usize = 10;
const PLACE_MS: u32 = 200;
/// Looks with no new icon after which the list counts as complete.
const CALM_LOOKS: u32 = 5;
/// The same after icons came or went: Windows may move the others only a
/// moment later.
const CALM_LOOKS_CHANGED: u32 = 10;
/// How often an icon that keeps being moved away is put back.
const MAX_TRIES: u32 = 8;
/// The most looks (a huge or slow desktop keeps what is placed by then).
const MAX_LOOKS: u32 = 100;
/// Notes where the icons are, a moment after the mouse or keyboard was used.
pub const TIMER_SAVE: usize = 11;
const SAVE_MS: u32 = 1500;
/// Brings the icons in line with the desktop's folders, a moment after a change.
pub const TIMER_SYNC: usize = 12;
const SYNC_MS: u32 = 300;
/// The same while files that were just dropped arrive.
const SYNC_DROP_MS: u32 = 50;
/// How long after a drop, or its last file, new icons are taken to come from it.
const DROP_MS: u128 = 10_000;

/// Windows' default size on the desktop ("Medium icons").
const ICON_SIZE: i32 = 48;
/// The choices of the View menu that are kept.
const KEPT_FLAGS: u32 = (FWF_AUTOARRANGE.0 | FWF_SNAPTOGRID.0) as u32;

/// `desktop-icons.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Layout {
    icon_size: i32,
    /// `KEPT_FLAGS` as Windows has them.
    flags: u32,
    /// Icon by its full name = its place on the screen.
    places: BTreeMap<String, (i32, i32)>,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            icon_size: ICON_SIZE,
            flags: FWF_SNAPTOGRID.0 as u32,
            places: BTreeMap::new(),
        }
    }
}

fn file() -> std::path::PathBuf {
    crate::paths::data_dir().join("desktop-icons.toml")
}

impl Layout {
    fn load() -> Layout {
        let text = std::fs::read_to_string(file()).unwrap_or_default();
        toml::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!("saved icon places not read: {e}");
            Layout::default()
        })
    }

    fn save(&self) {
        match toml::to_string(self) {
            Ok(text) => {
                if let Err(e) = util::write_atomic(&file(), text) {
                    tracing::warn!("icon places not saved: {e}");
                }
            }
            Err(e) => tracing::warn!("icon places not saved: {e}"),
        }
    }

    /// Takes over where the icons are `now`. One that didn't move since
    /// `before` keeps its saved place: it may be elsewhere only because its
    /// monitor is away. Icons that no longer exist are forgotten.
    fn note(&mut self, now: &BTreeMap<String, (i32, i32)>, before: &BTreeMap<String, (i32, i32)>) {
        if now.is_empty() {
            return; // being listed again, or not answering
        }
        self.places.retain(|name, _| now.contains_key(name));
        for (name, at) in now {
            if before.get(name) != Some(at) || !self.places.contains_key(name) {
                self.places.insert(name.clone(), *at);
            }
        }
    }
}

/// Icons being put back.
#[derive(Default)]
struct Placing {
    looks: u32,
    calm: u32,
    count: usize,
    /// Icons came or went, rather than all being listed for the first time.
    changed: bool,
    /// Windows is listing them all, so what it shows is incomplete.
    listing: bool,
    put: HashMap<String, Put>,
    /// Where new icons go (on the screen), before any saved place.
    wanted: BTreeMap<String, (i32, i32)>,
}

/// One icon being put in its place.
#[derive(Default)]
struct Put {
    tries: u32,
    /// Where it was found after it had been put in its place.
    landed: Option<(i32, i32)>,
}

impl Put {
    /// Whether to move the icon, found at `at` instead of in its place.
    /// Windows moves icons again when it makes room for new ones or lists
    /// them anew. Where an icon ends up twice is where Windows wants it
    /// (it keeps to its grid).
    fn again(&mut self, at: (i32, i32)) -> bool {
        if self.tries >= MAX_TRIES || self.landed == Some(at) {
            return false;
        }
        if self.tries > 0 {
            self.landed = Some(at);
        }
        self.tries += 1;
        true
    }
}

struct Icons {
    view: IShellView,
    folder: IFolderView2,
    /// Windows' folder view, and the list in it that holds the icons.
    window: HWND,
    list: HWND,
    layout: Layout,
    /// Where the icons were when last looked at.
    before: BTreeMap<String, (i32, i32)>,
    /// `layout` has changes that are not in the file yet.
    unsaved: bool,
    placing: Option<Placing>,
    areas: Vec<RECT>,
    folders: FolderWatch,
    /// Windows' choice of system icons.
    settings: Option<KeyWatch>,
    /// Windows was told to list everything anew because it didn't take single
    /// changes: not again before the next change.
    relisted: bool,
    dropped: Option<Dropped>,
}

impl Icons {
    /// Where an icon belongs on the screen, if that is known.
    fn place_of(&self, name: &str) -> Option<(i32, i32)> {
        let wanted = self.placing.as_ref().and_then(|p| p.wanted.get(name));
        wanted.or_else(|| self.layout.places.get(name)).copied()
    }
}

/// Files dropped on empty space, which arrive a little later. Windows' view
/// often adds their icons itself, in the first free place.
struct Dropped {
    /// Where on the screen.
    at: POINT,
    /// When, or when the last of them came.
    when: Instant,
    /// The icons that were there before, and those that came since.
    known: HashSet<String>,
    /// How many came.
    count: i32,
    /// What the names of the new files begin with, if that is known.
    from: Option<Vec<String>>,
}

/// A file's name without its folder and extension, to compare.
fn stem(path: &str) -> String {
    let name = path.rsplit('\\').next().unwrap_or(path);
    let end = name.rfind('.').filter(|n| *n > 0).unwrap_or(name.len());
    name[..end].to_lowercase()
}

/// Whether `path` can be a copy of, or a shortcut to, a file with this stem:
/// "a - Copy.txt" or "a.txt - Shortcut.lnk", but not "apple.txt".
fn made_from(path: &str, of: &str) -> bool {
    let name = path.rsplit('\\').next().unwrap_or(path).to_lowercase();
    name.strip_prefix(of)
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

impl Dropped {
    /// Which of the icons `now` came with this drop, and the number of each.
    fn arrived(&mut self, now: &HashSet<String>) -> Vec<(i32, String)> {
        let gone = self.known.difference(now).count();
        let mut new: Vec<String> = now.difference(&self.known).cloned().collect();
        self.known.clone_from(now);
        // As many went as came: files were renamed.
        if new.is_empty() || new.len() == gone {
            return Vec::new();
        }
        // Others only happened to appear now.
        if let Some(from) = &self.from {
            new.retain(|n| from.iter().any(|f| made_from(n, f)));
        }
        if new.is_empty() {
            return Vec::new();
        }
        new.sort();
        self.when = Instant::now();
        let first = self.count;
        self.count += new.len() as i32;
        (first..).zip(new).collect()
    }
}

thread_local! {
    static ICONS: RefCell<Option<Icons>> = const { RefCell::new(None) };
}

/// Reads from the icons' state. Never call Windows' view inside: it can send
/// messages that come back here.
fn with<R>(f: impl FnOnce(&mut Icons) -> R) -> Option<R> {
    ICONS.with(|i| i.borrow_mut().as_mut().map(f))
}

/// Shows or removes the icons in the desktop window.
pub fn set(desktop: HWND, on: bool) {
    let shown = with(|_| ()).is_some();
    if on && !shown {
        // Nothing is drawn until the view is set up: it starts out white.
        let visible = unsafe { IsWindowVisible(desktop) }.as_bool();
        if visible {
            unsafe {
                SendMessageW(desktop, WM_SETREDRAW, Some(WPARAM(0)), None);
            }
        }
        match open(desktop) {
            Ok(i) => {
                ICONS.with(|x| *x.borrow_mut() = Some(i));
                tracing::info!("desktop icons shown");
                refit(desktop);
            }
            Err(e) => tracing::error!("Windows' desktop icons could not be shown: {e}"),
        }
        if visible {
            unsafe {
                SendMessageW(desktop, WM_SETREDRAW, Some(WPARAM(1)), None);
                let _ = RedrawWindow(
                    Some(desktop),
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                );
            }
        }
    } else if !on && shown {
        close(desktop);
    }
}

fn open(desktop: HWND) -> windows::core::Result<Icons> {
    let layout = Layout::load();
    let mut area = RECT::default();
    unsafe {
        GetClientRect(desktop, &mut area)?;
        let view: IShellView = SHGetDesktopFolder()?.CreateViewObject(desktop)?;
        let browser: IShellBrowser = Browser {
            desktop: util::hwnd_to_isize(desktop),
        }
        .into();
        let look = FWF_DESKTOP.0
            | FWF_TRANSPARENT.0
            | FWF_NOCLIENTEDGE.0
            | FWF_NOSCROLL.0
            // Explorer's own saved desktop is left alone.
            | FWF_NOBROWSERVIEWSTATE.0;
        let settings = FOLDERSETTINGS {
            ViewMode: FVM_ICON.0 as u32,
            fFlags: look as u32 | (layout.flags & KEPT_FLAGS),
        };
        let window = view.CreateViewWindow(None, &settings, &browser, &area)?;
        let shown = (|| {
            let folder: IFolderView2 = view.cast()?;
            let list = FindWindowExW(Some(window), None, w!("SysListView32"), PCWSTR::null())?;
            Ok((folder, list))
        })();
        let (folder, list) = match shown {
            Ok(x) => x,
            Err(e) => {
                let _ = view.DestroyViewWindow();
                return Err(e);
            }
        };
        let _ = folder.SetViewModeAndIconSize(FVM_ICON, layout.icon_size.clamp(16, 256));
        // The wallpaper shows through, with white names on it. The list asks
        // its parent, the view, for what is behind it.
        let _ = SetWindowSubclass(window, Some(behind), 1, 0);
        let none = Some(LPARAM(CLR_NONE as isize));
        SendMessageW(list, LVM_SETBKCOLOR, None, none);
        SendMessageW(list, LVM_SETTEXTBKCOLOR, None, none);
        SendMessageW(list, LVM_SETTEXTCOLOR, None, Some(LPARAM(0x00FF_FFFF)));
        let _ = view.UIActivate(SVUIA_ACTIVATE_NOFOCUS.0 as u32);
        dropping::accept(desktop, list);
        let _ = ShowWindow(window, SW_SHOWNA);
        Ok(Icons {
            view,
            folder,
            window,
            list,
            layout,
            before: BTreeMap::new(),
            unsaved: false,
            placing: None,
            areas: Vec::new(),
            folders: FolderWatch::new(),
            settings: KeyWatch::new(contents::HIDDEN_KEY),
            relisted: false,
            dropped: None,
        })
    }
}

/// Windows' folder view, asked to draw its background: the desktop window's.
/// (Both windows start at the same corner.)
unsafe extern "system" fn behind(
    h: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND | WM_PRINTCLIENT => {
            super::window::paint(h, HDC(w.0 as *mut _));
            LRESULT(1)
        }
        WM_NOTIFY
            if matches!(
                (*(l.0 as *const NMHDR)).code,
                LVN_BEGINDRAG | LVN_BEGINRDRAG
            ) =>
        {
            let at = (*(l.0 as *const NMLISTVIEW)).ptAction;
            dropping::from_here(at, || DefSubclassProc(h, msg, w, l))
        }
        // Something may have been chosen from Windows' menu ("Auto arrange").
        WM_EXITMENULOOP => {
            if let Ok(desktop) = GetParent(h) {
                used(desktop);
            }
            DefSubclassProc(h, msg, w, l)
        }
        WM_NCDESTROY => {
            let _ = RemoveWindowSubclass(h, Some(behind), 1);
            DefSubclassProc(h, msg, w, l)
        }
        _ => DefSubclassProc(h, msg, w, l),
    }
}

/// Saves the icons' places and removes the view.
pub fn close(desktop: HWND) {
    save();
    let Some(i) = ICONS.with(|x| x.borrow_mut().take()) else {
        return;
    };
    unsafe {
        let _ = KillTimer(Some(desktop), TIMER_PLACE);
        let _ = KillTimer(Some(desktop), TIMER_SAVE);
        let _ = KillTimer(Some(desktop), TIMER_SYNC);
        dropping::refuse(i.list);
        let _ = i.view.UIActivate(SVUIA_DEACTIVATE.0 as u32);
        let _ = i.view.DestroyViewWindow();
    }
    tracing::info!("desktop icons removed");
}

/// The monitors or the room beside docked bars changed: icons keep to the
/// free part of each monitor, and go back to their places on it.
pub fn refit(desktop: HWND) {
    let Some((window, list, old)) = with(|i| (i.window, i.list, i.areas.clone())) else {
        return;
    };
    let origin = crate::shell::virtual_screen();
    let mut monitors = crate::monitors::all();
    // New icons go to the first area: the main monitor, which is at (0, 0).
    monitors.sort_by_key(|m| (m.rect.left, m.rect.top) != (0, 0));
    let areas: Vec<RECT> = monitors
        .iter()
        .map(|m| RECT {
            left: m.work.left - origin.left,
            top: m.work.top - origin.top,
            right: m.work.right - origin.left,
            bottom: m.work.bottom - origin.top,
        })
        .collect();
    if areas == old {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            origin.right - origin.left,
            origin.bottom - origin.top,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        SendMessageW(
            list,
            LVM_SETWORKAREAS,
            Some(WPARAM(areas.len())),
            Some(LPARAM(areas.as_ptr() as isize)),
        );
        SetTimer(Some(desktop), TIMER_PLACE, PLACE_MS, None);
    }
    with(|i| {
        i.areas = areas;
        i.placing = Some(Placing {
            listing: true,
            ..Default::default()
        });
    });
}

/// Name and place (in the view) of every icon.
fn places(folder: &IFolderView2) -> Vec<(String, Id, POINT)> {
    let mut out = Vec::new();
    unsafe {
        for n in 0..folder.ItemCount(SVGIO_ALLVIEW).unwrap_or(0) {
            // Relative to the desktop, the root of all: a full id as well.
            let Ok(id) = folder.Item(n).map(Id::new) else {
                continue;
            };
            let at = folder.GetItemPosition(id.get());
            if let (Some(name), Ok(at)) = (contents::name_of(id.get()), at) {
                out.push((name, id, at));
            }
        }
    }
    out
}

/// Where every icon is on the screen.
fn on_screen(folder: &IFolderView2) -> BTreeMap<String, (i32, i32)> {
    let origin = crate::shell::virtual_screen();
    places(folder)
        .into_iter()
        .map(|(name, _, at)| (name, (at.x + origin.left, at.y + origin.top)))
        .collect()
}

/// `TIMER_PLACE`: Windows lists the icons in the background, and may move the
/// others for new ones, so all are put in their places every moment until
/// nothing changes any more.
pub fn place(desktop: HWND) {
    let Some((folder, saved, areas)) =
        with(|i| (i.folder.clone(), i.layout.places.clone(), i.areas.clone()))
    else {
        return;
    };
    let arranged = unsafe { folder.GetCurrentFolderFlags() }
        .is_ok_and(|flags| flags & FWF_AUTOARRANGE.0 as u32 != 0);
    let origin = crate::shell::virtual_screen();
    let monitors: Vec<RECT> = crate::monitors::all().iter().map(|m| m.rect).collect();
    let step = spacing(&folder);
    let all = places(&folder);
    let mut moves = Vec::new();
    with(|i| {
        let Some(p) = i.placing.as_mut() else { return };
        if arranged {
            return; // Windows says where they go
        }
        let mut taken = Vec::new();
        let mut new = Vec::new();
        for (name, id, at) in &all {
            let Some(want) = p.wanted.get(name).or_else(|| saved.get(name)) else {
                new.push((name, id, (at.x, at.y)));
                continue;
            };
            if !visible(*want, &monitors) {
                taken.push((at.x, at.y));
                continue;
            }
            let to = (want.0 - origin.left, want.1 - origin.top);
            taken.push(to);
            if (at.x, at.y) != to && p.put.entry(name.clone()).or_default().again((at.x, at.y)) {
                moves.push((id.get(), POINT { x: to.0, y: to.1 }));
            }
        }
        // Windows gave new icons a place while the others were elsewhere. Once
        // those are back it shows which places are free.
        if p.calm < 2 {
            return;
        }
        for (name, id, at) in new {
            let to = if taken.iter().any(|t| overlap(*t, at, step)) {
                areas.first().and_then(|a| free_place(&taken, a, step))
            } else {
                None
            };
            taken.push(to.unwrap_or(at));
            if let Some(to) = to {
                let on_screen = (to.0 + origin.left, to.1 + origin.top);
                p.wanted.insert(name.clone(), on_screen);
                p.put.entry(name.clone()).or_default().again(at);
                moves.push((id.get(), POINT { x: to.0, y: to.1 }));
            }
        }
    });
    let moved = !moves.is_empty();
    move_to(&folder, moves);
    let count = all.len();
    // One that was dragged or dropped may be missing for a moment: Windows'
    // view takes out and adds again what changes. Its place is kept until then.
    let missing = with(|i| {
        let p = i.placing.as_ref().filter(|p| !p.listing)?;
        let gone = |n: &&String| !all.iter().any(|x| x.0 == **n);
        Some(p.wanted.keys().filter(gone).cloned().collect::<Vec<_>>())
    })
    .flatten()
    .filter(|names| !names.is_empty())
    .and_then(|names| Some((names, contents::list()?)))
    .is_some_and(|(names, there)| there.iter().any(|x| names.contains(&x.0)));
    drop(all);
    let finished = with(|i| {
        let Some(p) = i.placing.as_mut() else {
            return true;
        };
        p.looks += 1;
        p.calm = if count == p.count && !moved && !missing {
            p.calm + 1
        } else {
            0
        };
        p.count = count;
        let enough = if p.changed {
            CALM_LOOKS_CHANGED
        } else {
            CALM_LOOKS
        };
        p.calm >= enough || p.looks >= MAX_LOOKS
    });
    // Added if Windows doesn't. (Not each time: that would put it off.)
    if missing && with(|i| i.placing.as_ref().is_some_and(|p| p.looks % 5 == 0)) == Some(true) {
        sync_soon(desktop);
    }
    if finished != Some(false) {
        unsafe {
            let _ = KillTimer(Some(desktop), TIMER_PLACE);
        }
        let now = on_screen(&folder);
        tracing::info!(icons = now.len(), "desktop icons in place");
        with(|i| {
            i.before = now;
            // A new icon's place is where it is, not one noted in between.
            for name in i.placing.take().unwrap_or_default().wanted.keys() {
                i.layout.places.remove(name);
            }
        });
        save();
        // What Windows listed may have changed by now, or be too much.
        sync(desktop);
    }
}

/// Puts icons (by id) at places in the view.
fn move_to(folder: &IFolderView2, moves: Vec<(*const ITEMIDLIST, POINT)>) {
    if moves.is_empty() {
        return;
    }
    let (ids, to): (Vec<_>, Vec<_>) = moves.into_iter().unzip();
    let flags = (SVSI_POSITIONITEM.0 | SVSI_NOTAKEFOCUS.0) as u32;
    let r = unsafe {
        folder.SelectAndPositionItems(ids.len() as u32, ids.as_ptr(), Some(to.as_ptr()), flags)
    };
    if let Err(e) = r {
        tracing::warn!("icons not put in their places: {e}");
    }
}

/// The id of the icon with this number in the list.
pub fn id_of(icon: i32) -> Option<Id> {
    let folder = with(|i| i.folder.clone())?;
    unsafe { folder.Item(icon) }.ok().map(Id::new)
}

/// The selected icons were dragged this far.
pub fn shift(desktop: HWND, dx: i32, dy: i32) {
    let Some(folder) = with(|i| i.folder.clone()) else {
        return;
    };
    let origin = crate::shell::virtual_screen();
    let monitors: Vec<RECT> = crate::monitors::all().iter().map(|m| m.rect).collect();
    let mut moved = Vec::new();
    let mut last = -1;
    unsafe {
        // S_FALSE with -1: no more.
        while let Ok(n) = folder.GetSelectedItem(last) {
            if n <= last {
                break;
            }
            last = n;
            let Ok(id) = folder.Item(n).map(Id::new) else {
                continue;
            };
            let Ok(at) = folder.GetItemPosition(id.get()) else {
                continue;
            };
            let to = (at.x + dx, at.y + dy);
            // One that would end up where nobody can reach it stays.
            if visible((to.0 + origin.left, to.1 + origin.top), &monitors) {
                moved.push((id, POINT { x: to.0, y: to.1 }));
            }
        }
    }
    move_to(
        &folder,
        moved.iter().map(|(id, at)| (id.get(), *at)).collect(),
    );
    // Noted at once: when Windows moves icons for a new one a moment later,
    // these go back to where they were dragged.
    let now: Vec<_> = moved
        .iter()
        .filter_map(|(id, _)| {
            let at = unsafe { folder.GetItemPosition(id.get()) }.ok()?;
            let at = (at.x + origin.left, at.y + origin.top);
            Some((contents::name_of(id.get())?, at))
        })
        .collect();
    with(|i| {
        for (name, at) in now {
            if let Some(p) = i.placing.as_mut() {
                p.put.remove(&name);
                p.wanted.insert(name.clone(), at);
            }
            i.before.insert(name.clone(), at);
            i.layout.places.insert(name, at);
            i.unsaved = true;
        }
    });
    used(desktop);
}

/// Full names of the selected icons.
fn selected(folder: &IFolderView2) -> Vec<String> {
    let mut out = Vec::new();
    let mut last = -1;
    unsafe {
        // S_FALSE with -1: no more.
        while let Ok(n) = folder.GetSelectedItem(last) {
            if n <= last {
                break;
            }
            last = n;
            let id = folder.Item(n).map(Id::new);
            out.extend(id.ok().and_then(|id| contents::name_of(id.get())));
        }
    }
    out
}

/// Files are being dropped at `at` (on the screen): their icons belong there.
/// `ours`: they are made from the selected icons.
pub fn expect_at(at: POINT, ours: bool) {
    let Some(folder) = with(|i| i.folder.clone()) else {
        return;
    };
    let known = places(&folder).into_iter().map(|x| x.0).collect();
    // A system icon ("::{...}") doesn't tell what its shortcut will be called.
    let from = Some(selected(&folder))
        .filter(|all| ours && !all.is_empty() && !all.iter().any(|n| n.starts_with("::")))
        .map(|all| all.iter().map(|n| stem(n)).collect());
    with(|i| {
        i.dropped = Some(Dropped {
            at,
            when: Instant::now(),
            known,
            count: 0,
            from,
        })
    });
}

/// What to wait for: changes in the desktop's folders and system icons.
pub fn watched() -> Vec<HANDLE> {
    with(|i| {
        let mut all = i.folders.handles().to_vec();
        all.extend(i.settings.as_ref().map(|k| k.event));
        all
    })
    .unwrap_or_default()
}

/// One of `watched` was signalled.
pub fn changed(desktop: HWND, handle: HANDLE) {
    with(|i| match &i.settings {
        Some(k) if k.event == handle => k.arm(),
        _ => i.folders.again(handle),
    });
    sync_soon(desktop);
}

/// Files came, went or were renamed, or other system icons are wanted.
pub fn sync_soon(desktop: HWND) {
    let wait = with(|i| {
        i.relisted = false;
        i.dropped
            .take_if(|d| d.when.elapsed().as_millis() >= DROP_MS);
        if i.dropped.is_some() {
            SYNC_DROP_MS
        } else {
            SYNC_MS
        }
    });
    if let Some(wait) = wait {
        unsafe {
            SetTimer(Some(desktop), TIMER_SYNC, wait, None);
        }
    }
}

/// `TIMER_SYNC`: adds and removes icons until they are what `contents` lists.
/// Windows' view does so by itself only while Explorer runs.
pub fn sync(desktop: HWND) {
    unsafe {
        let _ = KillTimer(Some(desktop), TIMER_SYNC);
    }
    let Some((view, folder, list, placing, relisted)) = with(|i| {
        // More may come while the last ones are being put in their places.
        let placing = i.placing.as_ref().is_some_and(|p| p.listing);
        (
            i.view.clone(),
            i.folder.clone(),
            i.list,
            placing,
            i.relisted,
        )
    }) else {
        return;
    };
    // Not while a name is typed or icons are dragged: both would be cut off.
    // (While icons are being put back this is called at the end of that.)
    let typing = unsafe { util::class_name(GetFocus()) } == "Edit";
    if typing || dropping::dragging() {
        unsafe {
            SetTimer(Some(desktop), TIMER_SYNC, SAVE_MS, None);
        }
        return;
    }
    if placing {
        return;
    }
    let Some(wanted) = contents::list() else {
        tracing::warn!("Windows did not list the desktop's folder");
        return;
    };
    let shown = places(&folder);
    let (gone, new) = difference(&shown, &wanted);
    let dropped = places_for_dropped(&folder, &wanted);
    // Icons moved a moment ago must not go back to their old places. Not so
    // when Windows' view already added or removed some: then it may have
    // moved others too.
    let same = save();
    if gone.is_empty() && new.is_empty() {
        if !same || !dropped.is_empty() {
            put(desktop, dropped);
        }
        return;
    }
    if relisted {
        tracing::warn!(
            gone = gone.len(),
            new = new.len(),
            "Windows' view doesn't show the desktop's folder as it is"
        );
        return;
    }
    tracing::info!(
        gone = gone.len(),
        new = new.len(),
        "the desktop's icons changed"
    );
    let places_for_new = if let ([old], [new]) = (&gone[..], &new[..]) {
        // A renamed file stays where it was.
        let origin = crate::shell::virtual_screen();
        let at = (old.2.x + origin.left, old.2.y + origin.top);
        // Windows may just have moved it for others.
        let monitors: Vec<RECT> = crate::monitors::all().iter().map(|m| m.rect).collect();
        let saved = with(|i| i.place_of(&old.0)).flatten();
        let at = saved.filter(|at| visible(*at, &monitors)).unwrap_or(at);
        BTreeMap::from([(new.0.clone(), at)])
    } else {
        dropped
    };
    let changed = view.cast::<IShellFolderView>().and_then(|v| unsafe {
        for (_, id, _) in &gone {
            v.RemoveObject(Some(id.get()))?;
        }
        for (_, id) in &new {
            v.AddObject(id.get())?;
        }
        Ok(())
    });
    let now = places(&folder);
    let (gone, new) = difference(&now, &wanted);
    if changed.is_err() || !gone.is_empty() || !new.is_empty() {
        tracing::info!("listing the desktop anew: {changed:?}");
        with(|i| i.relisted = true);
        if let Err(e) = unsafe { view.Refresh() } {
            tracing::warn!("the desktop could not be listed anew: {e}");
        }
    }
    unsafe {
        let _ = InvalidateRect(Some(list), None, true);
    }
    // New icons go to their places, and after a new list all of them do.
    put(desktop, places_for_new);
}

/// Puts icons in their places, those in `wanted` there instead.
fn put(desktop: HWND, wanted: BTreeMap<String, (i32, i32)>) {
    with(|i| {
        // Those of a moment ago may not be in their places yet.
        let mut all = i.placing.take().unwrap_or_default().wanted;
        all.extend(wanted);
        i.placing = Some(Placing {
            changed: true,
            listing: i.relisted,
            wanted: all,
            ..Default::default()
        })
    });
    unsafe {
        SetTimer(Some(desktop), TIMER_PLACE, PLACE_MS, None);
    }
    // Those that are there already, at once. After a new list the view still
    // has the old icons for a moment.
    if with(|i| i.relisted) == Some(false) {
        place(desktop);
    }
}

type Shown = (String, Id, POINT);
type Wanted = (String, Id);

/// The icons that must go and the ones to add.
fn difference<'a>(shown: &'a [Shown], wanted: &'a [Wanted]) -> (Vec<&'a Shown>, Vec<&'a Wanted>) {
    let have: HashSet<&str> = shown.iter().map(|x| x.0.as_str()).collect();
    let want: HashSet<&str> = wanted.iter().map(|x| x.0.as_str()).collect();
    (
        shown
            .iter()
            .filter(|x| !want.contains(x.0.as_str()))
            .collect(),
        wanted
            .iter()
            .filter(|x| !have.contains(x.0.as_str()))
            .collect(),
    )
}

/// Where files go that came with a drop. Other new icons take the first free
/// place.
fn places_for_dropped(folder: &IFolderView2, wanted: &[Wanted]) -> BTreeMap<String, (i32, i32)> {
    let step = spacing(folder);
    let now: HashSet<String> = wanted.iter().map(|x| x.0.clone()).collect();
    with(|i| {
        let size = i.layout.icon_size;
        let Some(d) = i.dropped.as_mut() else {
            return BTreeMap::new();
        };
        let at = d.at;
        // One below the other, the first one's picture under the pointer.
        d.arrived(&now)
            .into_iter()
            .map(|(n, name)| (name, (at.x - size / 2, at.y - size / 2 + n * step.y)))
            .collect()
    })
    .unwrap_or_default()
}

/// How far apart Windows puts icons.
fn spacing(folder: &IFolderView2) -> POINT {
    let mut step = POINT { x: 75, y: 100 };
    unsafe {
        let _ = folder.GetSpacing(&mut step);
    }
    POINT {
        x: step.x.max(1),
        y: step.y.max(1),
    }
}

/// Whether icons at these places cover each other by more than a quarter.
fn overlap(a: (i32, i32), b: (i32, i32), step: POINT) -> bool {
    (a.0 - b.0).abs() < step.x * 3 / 4 && (a.1 - b.1).abs() < step.y * 3 / 4
}

/// The first place in `area` with no icon, in columns from the top left, in
/// line with the icons there.
fn free_place(taken: &[(i32, i32)], area: &RECT, step: POINT) -> Option<(i32, i32)> {
    let inside = |t: &&(i32, i32)| {
        (area.left..area.right).contains(&t.0) && (area.top..area.bottom).contains(&t.1)
    };
    let (x, y) = taken
        .iter()
        .filter(inside)
        .min()
        .map_or((0, 0), |t| (t.0 - area.left, t.1 - area.top));
    let column = |x| {
        (area.top + y % step.y..=area.bottom - step.y)
            .step_by(step.y as usize)
            .map(move |y| (x, y))
    };
    (area.left + x % step.x..=area.right - step.x)
        .step_by(step.x as usize)
        .flat_map(column)
        .find(|p| !taken.iter().any(|t| overlap(*t, *p, step)))
}

/// Whether enough of an icon at `at` is on a monitor to be seen and dragged.
fn visible(at: (i32, i32), monitors: &[RECT]) -> bool {
    monitors.iter().any(|m| {
        at.0 >= m.left - 16 && at.0 < m.right - 16 && at.1 >= m.top - 16 && at.1 < m.bottom - 16
    })
}

/// The mouse or keyboard was used on the desktop: icons may have moved.
pub fn used(desktop: HWND) {
    if with(|_| ()).is_some() {
        unsafe {
            SetTimer(Some(desktop), TIMER_SAVE, SAVE_MS, None);
        }
    }
}

/// `TIMER_SAVE`.
pub fn save_used(desktop: HWND) {
    if !save() {
        sync_soon(desktop);
    }
}

/// Saves the icons' places, size and arrangement if they changed. False when
/// other icons are there than before: Windows may have moved some for them,
/// so `sync` must put those back first.
fn save() -> bool {
    // While icons are being put back, their places mean nothing yet.
    let Some(Some(folder)) = with(|i| i.placing.is_none().then(|| i.folder.clone())) else {
        return true;
    };
    let now = on_screen(&folder);
    if with(|i| !now.is_empty() && !now.keys().eq(i.before.keys())) == Some(true) {
        // What was dragged is known all the same.
        let dragged = with(|i| std::mem::take(&mut i.unsaved).then(|| i.layout.clone()));
        if let Some(Some(l)) = dragged {
            l.save();
        }
        return false;
    }
    let (mut mode, mut size) = (FVM_ICON, 0);
    let flags = unsafe {
        let _ = folder.GetViewModeAndIconSize(&mut mode, &mut size);
        folder.GetCurrentFolderFlags()
    };
    let changed = with(|i| {
        let mut l = i.layout.clone();
        l.note(&now, &i.before);
        if size > 0 {
            l.icon_size = size;
        }
        if let Ok(f) = flags {
            l.flags = f & KEPT_FLAGS;
        }
        i.before = now;
        (std::mem::take(&mut i.unsaved) || l != i.layout).then(|| {
            i.layout = l.clone();
            l
        })
    });
    if let Some(Some(l)) = changed {
        l.save();
    }
    true
}

/// Keys for the icons (F2, Delete, Ctrl+C...). True when one was handled.
pub fn key(msg: &MSG) -> bool {
    if !(WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message) {
        return false;
    }
    let Some((view, window)) = with(|i| (i.view.clone(), i.window)) else {
        return false;
    };
    unsafe {
        // While a name is typed the keys are for the text.
        IsChild(window, msg.hwnd).as_bool()
            && util::class_name(GetFocus()) != "Edit"
            && view.TranslateAccelerator(msg) == windows::Win32::Foundation::S_OK
    }
}

/// The desktop window got the focus: the icons want it.
pub fn focus() {
    if let Some(list) = with(|i| i.list) {
        unsafe {
            let _ = SetFocus(Some(list));
        }
    }
}

/// Passes on a broadcast (colors, fonts, settings), which only top-level
/// windows get.
pub fn forward(msg: u32, w: WPARAM, l: LPARAM) {
    if let Some(window) = with(|i| i.window) {
        unsafe {
            SendMessageW(window, msg, Some(w), Some(l));
        }
    }
}

/// What Windows' folder view expects around it. `ICommDlgBrowser` is how it
/// asks which items to show.
#[implement(IShellBrowser, ICommDlgBrowser2, IServiceProvider)]
struct Browser {
    /// The desktop window (an HWND).
    desktop: isize,
}

type Done = windows::core::Result<()>;

impl IOleWindow_Impl for Browser_Impl {
    fn GetWindow(&self) -> windows::core::Result<HWND> {
        Ok(util::isize_to_hwnd(self.desktop))
    }
    fn ContextSensitiveHelp(&self, _on: BOOL) -> Done {
        Err(E_NOTIMPL.into())
    }
}

impl IShellBrowser_Impl for Browser_Impl {
    fn InsertMenusSB(&self, _menu: HMENU, _widths: *mut OLEMENUGROUPWIDTHS) -> Done {
        Err(E_NOTIMPL.into())
    }
    fn SetMenuSB(&self, _menu: HMENU, _ole: isize, _window: HWND) -> Done {
        Err(E_NOTIMPL.into())
    }
    fn RemoveMenusSB(&self, _menu: HMENU) -> Done {
        Err(E_NOTIMPL.into())
    }
    fn SetStatusTextSB(&self, _text: &PCWSTR) -> Done {
        Ok(())
    }
    fn EnableModelessSB(&self, _on: BOOL) -> Done {
        Ok(())
    }
    fn TranslateAcceleratorSB(&self, _msg: *const MSG, _id: u16) -> Done {
        Err(E_NOTIMPL.into())
    }
    /// A folder was opened: in a window of its own, the desktop stays.
    fn BrowseObject(&self, folder: *const ITEMIDLIST, flags: u32) -> Done {
        const ELSEWHERE: u32 = SBSP_PARENT | SBSP_NAVIGATEBACK | SBSP_NAVIGATEFORWARD;
        if folder.is_null() || flags & ELSEWHERE != 0 {
            return Err(E_NOTIMPL.into());
        }
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST,
            hwnd: util::isize_to_hwnd(self.desktop),
            lpIDList: folder as *mut _,
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        unsafe { ShellExecuteExW(&mut info) }
    }
    fn GetViewStateStream(
        &self,
        _mode: u32,
    ) -> windows::core::Result<windows::Win32::System::Com::IStream> {
        Err(E_NOTIMPL.into())
    }
    fn GetControlWindow(&self, _id: u32) -> windows::core::Result<HWND> {
        Err(E_NOTIMPL.into())
    }
    fn SendControlMsg(
        &self,
        _id: u32,
        _msg: u32,
        _w: WPARAM,
        _l: LPARAM,
        _result: *mut LRESULT,
    ) -> Done {
        Err(E_NOTIMPL.into())
    }
    fn QueryActiveShellView(&self) -> windows::core::Result<IShellView> {
        with(|i| i.view.clone()).ok_or_else(|| E_NOINTERFACE.into())
    }
    fn OnViewWindowActive(&self, _view: Ref<IShellView>) -> Done {
        Ok(())
    }
    fn SetToolbarItems(&self, _buttons: *const TBBUTTON, _count: u32, _flags: u32) -> Done {
        Err(E_NOTIMPL.into())
    }
}

impl ICommDlgBrowser_Impl for Browser_Impl {
    fn OnDefaultCommand(&self, _view: Ref<IShellView>) -> Done {
        Err(S_FALSE.into()) // open it as usual
    }
    fn OnStateChange(&self, _view: Ref<IShellView>, _change: u32) -> Done {
        Ok(())
    }
    fn IncludeObject(&self, _view: Ref<IShellView>, id: *const ITEMIDLIST) -> Done {
        match contents::name_of(id) {
            Some(name) if !contents::shown(&name) => Err(S_FALSE.into()),
            _ => Ok(()),
        }
    }
}

impl ICommDlgBrowser2_Impl for Browser_Impl {
    fn Notify(&self, _view: Ref<IShellView>, _what: u32) -> Done {
        Ok(())
    }
    fn GetDefaultMenuText(&self, _view: Ref<IShellView>, _text: PWSTR, _max: i32) -> Done {
        Err(S_FALSE.into()) // as it is
    }
    fn GetViewFlags(&self) -> windows::core::Result<u32> {
        // This is no file dialog: no "Select" in the menus.
        Ok(CDB2GVF_NOSELECTVERB)
    }
}

impl IServiceProvider_Impl for Browser_Impl {
    fn QueryService(
        &self,
        service: *const GUID,
        iid: *const GUID,
        out: *mut *mut core::ffi::c_void,
    ) -> Done {
        if service.is_null() || iid.is_null() || out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = std::ptr::null_mut();
            if *service == SID_STopLevelBrowser || *service == IShellBrowser::IID {
                let me: IShellBrowser = self.to_interface();
                return me.query(iid, out).ok();
            }
        }
        Err(E_NOINTERFACE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(list: &[(&str, (i32, i32))]) -> BTreeMap<String, (i32, i32)> {
        list.iter().map(|(n, p)| (n.to_string(), *p)).collect()
    }

    #[test]
    fn only_icons_that_moved_get_a_new_place() {
        let mut l = Layout {
            places: map(&[("a", (5000, 10)), ("b", (10, 10)), ("gone", (1, 1))]),
            ..Default::default()
        };
        // "a"'s monitor is away, so Windows shows it at (0, 0) meanwhile.
        let before = map(&[("a", (0, 0)), ("b", (10, 10))]);
        let now = map(&[("a", (0, 0)), ("b", (90, 10)), ("new", (0, 90))]);
        l.note(&now, &before);
        assert_eq!(
            l.places,
            map(&[("a", (5000, 10)), ("b", (90, 10)), ("new", (0, 90))])
        );
        // Moved by hand after all.
        l.note(&map(&[("a", (90, 90))]), &now);
        assert_eq!(l.places, map(&[("a", (90, 90))]));
        // An empty answer forgets nothing.
        l.note(&BTreeMap::new(), &now);
        assert_eq!(l.places.len(), 1);
    }

    #[test]
    fn an_icon_moved_away_is_put_back_until_it_stays() {
        // Put in its place, then moved for new icons, then for more of them.
        let mut p = Put::default();
        assert!(p.again((0, 300)));
        assert!(p.again((0, 300)));
        assert!(p.again((0, 600)));
        // Windows' grid has it a little off: left alone the second time.
        let mut p = Put::default();
        assert!(p.again((500, 500)));
        assert!(p.again((21, 2)));
        assert!(!p.again((21, 2)));
        // Never without end.
        let mut p = Put::default();
        assert_eq!((0..50).filter(|n| p.again((*n, 0))).count(), 8);
    }

    #[test]
    fn a_new_icon_goes_to_the_first_free_place() {
        let area = RECT {
            left: 0,
            top: 40,
            right: 300,
            bottom: 340,
        };
        let step = POINT { x: 75, y: 100 };
        let free = |taken: &[(i32, i32)]| free_place(taken, &area, step);
        assert_eq!(free(&[]), Some((0, 40)));
        assert_eq!(free(&[(21, 42), (21, 242)]), Some((21, 142)));
        assert_eq!(free(&[(21, 42), (21, 142), (21, 242)]), Some((96, 42)));
        // One between two places takes up both.
        assert_eq!(free(&[(21, 42), (21, 190)]), Some((96, 42)));
        // Icons on another monitor don't count.
        assert_eq!(free(&[(21, -900)]), Some((0, 40)));
        let full: Vec<_> = (0..4)
            .flat_map(|x| (0..3).map(move |y| (x * 75, 40 + y * 100)))
            .collect();
        assert_eq!(free(&full), None);
    }

    #[test]
    fn dropped_files_are_told_from_renamed_ones() {
        let set = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<HashSet<_>>();
        let mut d = Dropped {
            at: POINT::default(),
            when: Instant::now(),
            known: set(&["a", "b"]),
            count: 0,
            from: None,
        };
        assert!(d.arrived(&set(&["a", "b"])).is_empty());
        let two = [(0, "c".to_string()), (1, "d".to_string())];
        assert_eq!(d.arrived(&set(&["a", "b", "c", "d"])), two);
        assert!(d.arrived(&set(&["a", "b", "c", "e"])).is_empty());
        assert_eq!(
            d.arrived(&set(&["a", "b", "c", "e", "f"])),
            [(2, "f".to_string())]
        );
    }

    #[test]
    fn an_unrelated_file_does_not_come_from_a_drop() {
        let set = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<HashSet<_>>();
        let (a, copy, other) = (r"C:\D\A.b.txt", r"C:\D\A.b - Copy.txt", r"C:\D\new.txt");
        let mut d = Dropped {
            at: POINT::default(),
            when: Instant::now(),
            known: set(&[a]),
            count: 0,
            from: Some(vec![stem(a)]),
        };
        assert!(d.arrived(&set(&[a, other])).is_empty());
        let one = [(0, copy.to_string())];
        assert_eq!(d.arrived(&set(&[a, other, copy])), one);

        assert!(made_from(
            r"C:\D\a.txt - Shortcut.lnk",
            &stem(r"C:\D\a.txt")
        ));
        assert!(made_from(r"C:\D\v1.2 - Copy", &stem(r"C:\D\v1.2")));
        assert!(!made_from(r"C:\D\apple.txt", &stem(r"C:\D\a.txt")));
        assert_eq!(stem(r"C:\D\.profile"), ".profile");
    }

    #[test]
    fn the_file_reads_back_as_written() {
        let l = Layout {
            icon_size: 96,
            flags: 1,
            places: map(&[
                (r"C:\Users\a b\Desktop\x.y = z.lnk", (-20, 1500)),
                ("::{645FF040-5081-101B-9F08-00AA002F954E}", (21, 2)),
            ]),
        };
        let text = toml::to_string(&l).unwrap();
        assert_eq!(toml::from_str::<Layout>(&text).unwrap(), l);
        assert_eq!(toml::from_str::<Layout>("").unwrap(), Layout::default());
    }

    #[test]
    fn places_off_every_monitor_are_not_used() {
        let m = [
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            RECT {
                left: 0,
                top: -1080,
                right: 1920,
                bottom: 0,
            },
        ];
        assert!(visible((21, 2), &m));
        assert!(visible((21, -1000), &m));
        assert!(!visible((2000, 100), &m));
        assert!(!visible((100, 1079), &m));
    }
}
