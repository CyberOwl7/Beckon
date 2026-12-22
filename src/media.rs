//! What's playing, through Windows' media session API (the same one the
//! Windows volume flyout uses).
//!
//! A worker thread watches every app's media session and keeps a snapshot of
//! each: title, artist, app, play state and cover art (decoded to pixels). When
//! one changes, the worker posts `WM_BECKON_MEDIA` to the main window, which
//! tells the bar and the menus to repaint. Commands go to the worker too: to
//! one session by its id, or to Windows' current session (media keys).
//!
//! AIMP, which Windows doesn't know about, is asked by `aimp.rs`.

use std::cell::RefCell;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the main window when what's playing changes.
pub const WM_BECKON_MEDIA: u32 = WM_APP + 42;

/// How long to wait for an app to answer, so one that hangs can't stall the
/// others' media.
const ANSWER: Duration = Duration::from_secs(2);
/// An app that didn't say its song is asked again after this long...
const ASK_AGAIN: Duration = Duration::from_secs(2);
/// ...at most this many times, until its next song.
const ASKS: u32 = 5;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NowPlaying {
    /// Names this session for [`command_to`] as long as the app keeps it.
    pub id: u64,
    pub title: String,
    pub artist: String,
    /// The app's AUMID, e.g. "Spotify.exe" or "MSEdge".
    pub app: String,
    pub playing: bool,
    /// The session Windows sends the media keys to.
    pub current: bool,
    /// The cover art, for [`art`]; changes whenever the picture does.
    pub art_version: u64,
}

impl NowPlaying {
    /// "Title – Artist", or just the title.
    pub fn line(&self) -> String {
        if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} – {}", self.title, self.artist)
        }
    }
}

struct Art {
    version: u64,
    width: u32,
    height: u32,
    /// Premultiplied BGRA.
    pixels: Vec<u8>,
}

/// Every session with something to show, best first (see [`sort`]).
static STATE: Mutex<Vec<NowPlaying>> = Mutex::new(Vec::new());
/// The cover art of those sessions.
static ART: Mutex<Vec<Art>> = Mutex::new(Vec::new());
static WORKER: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    PlayPause,
    Next,
    Previous,
}

enum Msg {
    /// Sessions came or went, or another one became current.
    Sessions,
    /// This session's song changed.
    Song(u64),
    /// This session started or stopped playing.
    Playback(u64),
    Cmd(Cmd, Target),
    /// What AIMP plays, or that it closed.
    Aimp(Option<crate::aimp::Track>),
}

/// The id of AIMP's row. Windows' sessions count up from 1.
const AIMP: u64 = u64::MAX;

#[derive(Debug, Clone, Copy)]
enum Target {
    /// Windows' current session. When none takes the command, the media key is
    /// pressed instead if `keys` is set.
    Current { keys: bool },
    /// One session. Never falls back to a media key: that would reach another app.
    Session(u64),
}

type Session = GlobalSystemMediaTransportControlsSession;

/// A session the worker follows.
struct Watched {
    session: Session,
    /// Event registrations: song, playback.
    tokens: (i64, i64),
    info: NowPlaying,
}

impl Watched {
    fn new(session: Session, id: u64, tx: &Sender<Msg>) -> Watched {
        let (t1, t2) = (tx.clone(), tx.clone());
        let a = session
            .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                let _ = t1.send(Msg::Song(id));
                Ok(())
            }))
            .unwrap_or(0);
        let b = session
            .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                let _ = t2.send(Msg::Playback(id));
                Ok(())
            }))
            .unwrap_or(0);
        let app = aumid(&session);
        Watched {
            session,
            tokens: (a, b),
            info: NowPlaying {
                id,
                app,
                ..Default::default()
            },
        }
    }

    /// Reads the song and its cover.
    fn read_song(&mut self, next_art: &mut u64) -> Read {
        let Some(props) = self
            .session
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(answer)
        else {
            return Read::Failed;
        };
        let text = |h: windows::core::Result<windows::core::HSTRING>| {
            h.map(|h| String::from_utf16_lossy(&h)).unwrap_or_default()
        };
        let (title, artist) = (text(props.Title()), text(props.Artist()));
        let same = title == self.info.title && artist == self.info.artist;
        self.info.title = title;
        self.info.artist = artist;
        // Apps may name the song first and change its cover a moment later (a
        // browser going from one tab's media to another's does), so the cover
        // is read every time, also for a song that has one.
        let cover = props.Thumbnail().ok().map(|t| decode_art(&t).ok());
        match cover {
            // It has one that can't be read right now: keep the song's old one.
            Some(None) if same => {}
            cover => set_art(&mut self.info, cover.flatten(), next_art),
        }
        if same {
            Read::Same
        } else {
            Read::New
        }
    }

    fn read_playback(&mut self) {
        self.info.playing = self
            .session
            .GetPlaybackInfo()
            .and_then(|i| i.PlaybackStatus())
            .is_ok_and(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
    }

    fn unwatch(&self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.tokens.0);
        let _ = self.session.RemovePlaybackInfoChanged(self.tokens.1);
    }
}

/// What came of reading a session's song.
#[derive(Clone, Copy, PartialEq)]
enum Read {
    New,
    Same,
    /// The app did not answer (in time).
    Failed,
}

/// Gives `info` this cover (width, height, pixels), under a new version only
/// if the picture differs from the one it has.
fn set_art(info: &mut NowPlaying, cover: Option<(u32, u32, Vec<u8>)>, next_art: &mut u64) {
    let Some((width, height, pixels)) = cover else {
        info.art_version = 0;
        return;
    };
    let Ok(mut arts) = ART.lock() else { return };
    if arts.iter().any(|a| {
        a.version == info.art_version
            && (a.width, a.height) == (width, height)
            && a.pixels == pixels
    }) {
        return;
    }
    *next_art += 1;
    info.art_version = *next_art;
    arts.push(Art {
        version: *next_art,
        width,
        height,
        pixels,
    });
}

/// AIMP's row for `track`. `old` is the row it had, and `cover` the image that
/// row's picture was made from.
fn aimp_row(
    track: crate::aimp::Track,
    old: Option<NowPlaying>,
    cover: &mut Option<std::sync::Arc<Vec<u8>>>,
    next_art: &mut u64,
) -> NowPlaying {
    let mut row = NowPlaying {
        id: AIMP,
        title: track.title,
        artist: track.artist,
        app: "AIMP.exe".into(),
        playing: track.playing,
        current: false,
        art_version: old.map_or(0, |o| o.art_version),
    };
    if *cover != track.cover {
        let art = track.cover.as_ref().and_then(|c| decode_image(c).ok());
        set_art(&mut row, art, next_art);
        *cover = track.cover;
    }
    row
}

fn aumid(s: &Session) -> String {
    s.SourceAppUserModelId()
        .map(|h| String::from_utf16_lossy(&h))
        .unwrap_or_default()
}

/// The operation's result, unless it fails or takes longer than [`ANSWER`].
fn answer<T: windows::core::RuntimeType + 'static>(
    op: windows_future::IAsyncOperation<T>,
) -> Option<T> {
    let (tx, rx) = channel();
    op.when(move |_| {
        let _ = tx.send(());
    })
    .ok()?;
    rx.recv_timeout(ANSWER).ok()?;
    op.GetResults().ok()
}

/// Which of `old` each of `new` continues, if any. Sessions are (identity,
/// app): the same object, else one of the same app whose object is gone
/// (Windows may hand out a new object for a session it already listed).
fn continues(old: &[(usize, String)], new: &[(usize, String)]) -> Vec<Option<usize>> {
    let mut taken = vec![false; old.len()];
    let mut out: Vec<Option<usize>> = new
        .iter()
        .map(|(p, _)| {
            let i = old.iter().position(|(q, _)| q == p)?;
            taken[i] = true;
            Some(i)
        })
        .collect();
    for (o, (_, app)) in out.iter_mut().zip(new) {
        if o.is_none() {
            *o = (0..old.len()).find(|&i| !taken[i] && old[i].1 == *app);
            if let Some(i) = *o {
                taken[i] = true;
            }
        }
    }
    out
}

/// Follows the sessions Windows lists now; returns the ids to read afresh.
fn sync(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    watched: &mut Vec<Watched>,
    next_id: &mut u64,
    tx: &Sender<Msg>,
) -> Vec<u64> {
    let mut fresh = Vec::new();
    if let Ok(list) = manager.GetSessions() {
        let sessions: Vec<Session> = list.into_iter().collect();
        let old: Vec<(usize, String)> = watched
            .iter()
            .map(|w| (w.session.as_raw() as usize, w.info.app.clone()))
            .collect();
        let new: Vec<(usize, String)> = sessions
            .iter()
            .map(|s| (s.as_raw() as usize, aumid(s)))
            .collect();
        let from = continues(&old, &new);
        let mut before: Vec<Option<Watched>> = watched.drain(..).map(Some).collect();
        for (s, from) in sessions.into_iter().zip(from) {
            let w = match from.and_then(|i| before[i].take()) {
                Some(w) if w.session.as_raw() == s.as_raw() => w,
                Some(w) => {
                    // Same session, new object: move over to it.
                    w.unwatch();
                    let mut n = Watched::new(s, w.info.id, tx);
                    n.info = w.info;
                    fresh.push(n.info.id);
                    n
                }
                None => {
                    *next_id += 1;
                    fresh.push(*next_id);
                    Watched::new(s, *next_id, tx)
                }
            };
            watched.push(w);
        }
        for w in before.into_iter().flatten() {
            w.unwatch();
        }
    }
    let current = manager.GetCurrentSession().ok();
    let at = current.as_ref().and_then(|c| {
        let app = aumid(c);
        watched
            .iter()
            .position(|w| w.session.as_raw() == c.as_raw())
            .or_else(|| watched.iter().position(|w| w.info.app == app))
    });
    for (i, w) in watched.iter_mut().enumerate() {
        w.info.current = Some(i) == at;
    }
    fresh
}

/// What to show of the watched sessions: those with a song, and any that plays
/// without naming one (shown by its app's name).
fn shown(infos: impl Iterator<Item = NowPlaying>) -> Vec<NowPlaying> {
    let mut list: Vec<NowPlaying> = infos
        .filter_map(|mut n| {
            if n.title.trim().is_empty() {
                if !n.artist.trim().is_empty() {
                    n.title = std::mem::take(&mut n.artist);
                } else if n.playing {
                    n.title = app_label(&n.app);
                } else {
                    return None;
                }
            }
            Some(n)
        })
        .collect();
    sort(&mut list);
    list
}

/// Playing before paused; among those, Windows' current session first, then
/// the oldest.
fn sort(list: &mut [NowPlaying]) {
    list.sort_by_key(|n| (!n.playing, !n.current, n.id));
}

/// A readable name from an AUMID: "Spotify.exe" is "Spotify", and
/// "Microsoft.ZuneMusic_8wekyb3d8bbwe!App" is "ZuneMusic".
fn app_label(aumid: &str) -> String {
    let name = match aumid.split_once('!') {
        Some((family, "App" | "app")) => {
            let package = family.split('_').next().unwrap_or(family);
            package.rsplit('.').next().unwrap_or(package)
        }
        Some((_, app)) => app,
        None => aumid.rsplit('\\').next().unwrap_or(aumid),
    };
    let name = name.strip_suffix(".exe").unwrap_or(name);
    if name.is_empty() {
        "Unknown app".into()
    } else {
        name.into()
    }
}

fn worker() -> Option<Sender<Msg>> {
    WORKER.get().and_then(|m| m.lock().ok().map(|s| s.clone()))
}

/// Starts watching media sessions; changes are posted to `notify`.
pub fn start(notify: HWND) {
    if WORKER.get().is_some() {
        return;
    }
    let (tx, rx) = channel::<Msg>();
    let _ = WORKER.set(Mutex::new(tx.clone()));
    let notify = notify.0 as isize;
    crate::aimp::start();
    let _ = std::thread::Builder::new()
        .name("beckon-media".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let manager = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                .and_then(|op| op.join())
            {
                Ok(m) => Some(m),
                Err(e) => {
                    // AIMP and the media keys still work.
                    tracing::warn!("media sessions unavailable: {e}");
                    None
                }
            };
            let (t1, t2) = (tx.clone(), tx.clone());
            if let Some(manager) = &manager {
                let _ = manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                    let _ = t1.send(Msg::Sessions);
                    Ok(())
                }));
                let _ = manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
                    let _ = t2.send(Msg::Sessions);
                    Ok(())
                }));
            }
            let mut watched: Vec<Watched> = Vec::new();
            let (mut next_id, mut next_art) = (0u64, 0u64);
            let _ = tx.send(Msg::Sessions);
            let mut aimp: Option<NowPlaying> = None;
            let mut aimp_cover = None;
            // Sessions to read once more, and how often that was tried: the
            // song could not be read, or is new and its cover may still change.
            let mut late: Vec<(u64, u32)> = Vec::new();
            loop {
                let first = if late.is_empty() {
                    rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                } else {
                    rx.recv_timeout(ASK_AGAIN)
                };
                if matches!(first, Err(RecvTimeoutError::Disconnected)) {
                    return;
                }
                // Events come in bursts: read each session once per burst.
                let (mut sessions, mut songs, mut playback) = (false, Vec::new(), Vec::new());
                let mut aimp_news = None;
                if first.is_err() {
                    songs.extend(late.iter().map(|(id, _)| *id));
                }
                for msg in first.into_iter().chain(rx.try_iter()) {
                    match msg {
                        Msg::Sessions => sessions = true,
                        Msg::Song(id) => {
                            late.retain(|(l, _)| *l != id);
                            songs.push(id);
                        }
                        Msg::Playback(id) => playback.push(id),
                        Msg::Cmd(c, Target::Current { keys }) => {
                            let now = manager.as_ref().and_then(|m| m.GetCurrentSession().ok());
                            run_cmd(now.as_ref(), c, keys);
                        }
                        Msg::Aimp(track) => aimp_news = Some(track),
                        Msg::Cmd(c, Target::Session(AIMP)) => crate::aimp::command(c),
                        Msg::Cmd(c, Target::Session(id)) => {
                            if let Some(w) = watched.iter().find(|w| w.info.id == id) {
                                run_cmd(Some(&w.session), c, false);
                            }
                        }
                    }
                }
                if !sessions && songs.is_empty() && playback.is_empty() && aimp_news.is_none() {
                    continue;
                }
                match aimp_news {
                    Some(Some(track)) => {
                        aimp = Some(aimp_row(track, aimp, &mut aimp_cover, &mut next_art));
                    }
                    Some(None) => (aimp, aimp_cover) = (None, None),
                    None => {}
                }
                if let (true, Some(manager)) = (sessions, &manager) {
                    let fresh = sync(manager, &mut watched, &mut next_id, &tx);
                    songs.extend(&fresh);
                    playback.extend(&fresh);
                }
                for w in &mut watched {
                    if songs.contains(&w.info.id) {
                        let id = w.info.id;
                        let tries = late.iter().find(|(l, _)| *l == id).map_or(0, |l| l.1) + 1;
                        late.retain(|(l, _)| *l != id);
                        match w.read_song(&mut next_art) {
                            Read::Failed if tries < ASKS => late.push((id, tries)),
                            // Once more, in case the app changes the cover
                            // without saying so.
                            Read::New => late.push((id, ASKS)),
                            _ => {}
                        }
                    }
                    if playback.contains(&w.info.id) {
                        w.read_playback();
                    }
                }
                late.retain(|(id, _)| watched.iter().any(|w| w.info.id == *id));
                if let Ok(mut arts) = ART.lock() {
                    arts.retain(|a| {
                        watched
                            .iter()
                            .map(|w| &w.info)
                            .chain(&aimp)
                            .any(|n| n.art_version == a.version)
                    });
                }
                // With a plug-in, AIMP does tell Windows; then that row is enough.
                let known = watched
                    .iter()
                    .any(|w| is_app(&w.info.app, "aimp.exe") && !w.info.title.is_empty());
                let snap = shown(
                    watched
                        .iter()
                        .map(|w| w.info.clone())
                        .chain(aimp.clone().filter(|_| !known)),
                );
                let changed = STATE.lock().is_ok_and(|mut st| {
                    let changed = *st != snap;
                    *st = snap;
                    changed
                });
                if changed {
                    unsafe {
                        let _ = PostMessageW(
                            Some(crate::util::isize_to_hwnd(notify)),
                            WM_BECKON_MEDIA,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
        });
}

/// Sends `c` to `session`. Without one (or if it refuses), presses the media
/// key instead when `keys` is set.
fn run_cmd(session: Option<&Session>, c: Cmd, keys: bool) {
    let ok = session
        .and_then(|s| {
            let op = match c {
                Cmd::PlayPause => s.TryTogglePlayPauseAsync(),
                Cmd::Next => s.TrySkipNextAsync(),
                Cmd::Previous => s.TrySkipPreviousAsync(),
            };
            answer(op.ok()?)
        })
        .unwrap_or(false);
    let app = session.map(aumid);
    let app = app.as_deref().unwrap_or("no app");
    tracing::info!("media button {c:?} sent to {app}: taken {ok}");
    if !ok && keys {
        tracing::info!("media key pressed instead: any app may answer it");
        crate::system::media(match c {
            Cmd::PlayPause => crate::system::Media::PlayPause,
            Cmd::Next => crate::system::Media::Next,
            Cmd::Previous => crate::system::Media::Previous,
        });
    }
}

/// Decodes cover art to premultiplied BGRA, at most 128 px on a side.
fn decode_art(
    t: &windows::Storage::Streams::IRandomAccessStreamReference,
) -> windows::core::Result<(u32, u32, Vec<u8>)> {
    use windows::Win32::System::WinRT::CreateStreamOverRandomAccessStream;
    let stream = answer(t.OpenReadAsync()?).ok_or_else(windows::core::Error::empty)?;
    decode_stream(&unsafe { CreateStreamOverRandomAccessStream(&stream)? })
}

/// Same, from an image file in memory.
fn decode_image(file: &[u8]) -> windows::core::Result<(u32, u32, Vec<u8>)> {
    let stream = unsafe { windows::Win32::UI::Shell::SHCreateMemStream(Some(file)) };
    decode_stream(&stream.ok_or_else(windows::core::Error::empty)?)
}

fn decode_stream(istream: &IStream) -> windows::core::Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let dec =
            wic.CreateDecoderFromStream(istream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h)?;
        let k = (128.0 / w.max(h).max(1) as f32).min(1.0);
        let (tw, th) = (
            ((w as f32 * k) as u32).max(1),
            ((h as f32 * k) as u32).max(1),
        );
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&frame, tw, th, WICBitmapInterpolationModeFant)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )?;
        let mut px = vec![0u8; (tw * th * 4) as usize];
        conv.CopyPixels(std::ptr::null(), tw * 4, &mut px)?;
        Ok((tw, th, px))
    }
}

/// Every app's media: playing first, then paused.
pub fn all() -> Vec<NowPlaying> {
    STATE.lock().map(|s| s.clone()).unwrap_or_default()
}

/// The one to show where there is room for one, and how many others there are.
pub fn first() -> Option<(NowPlaying, usize)> {
    let s = STATE.lock().ok()?;
    s.first().map(|n| (n.clone(), s.len() - 1))
}

/// The order of a list of players on screen. It's settled when the list opens,
/// so that pausing one doesn't move its buttons from under the pointer; media
/// that shows up meanwhile goes at the end.
#[derive(Default)]
pub struct Order(Vec<u64>);

impl Order {
    /// The order [`all`] has now.
    pub fn now() -> Order {
        crate::aimp::check();
        Order(all().iter().map(|n| n.id).collect())
    }

    /// Every app's media, in this order.
    pub fn list(&mut self) -> Vec<NowPlaying> {
        self.arrange(all())
    }

    fn arrange(&mut self, mut list: Vec<NowPlaying>) -> Vec<NowPlaying> {
        for n in &list {
            if !self.0.contains(&n.id) {
                self.0.push(n.id);
            }
        }
        list.sort_by_key(|n| self.0.iter().position(|id| *id == n.id));
        list
    }
}

/// Whether the app with this AUMID could be the program `exe` ("brave.exe").
fn is_app(aumid: &str, exe: &str) -> bool {
    let key = aumid.trim_end_matches(".exe").to_lowercase();
    let exe = exe.to_lowercase();
    let exe = exe.trim_end_matches(".exe");
    !exe.is_empty() && key.contains(exe)
}

/// The media a window is playing: its title has the song's, and it belongs to
/// the app (or no open window clearly does: some AUMIDs don't name their app).
/// `list` is [`all`]; `exe` is the window's program file name.
pub fn of_window<'a>(list: &'a [NowPlaying], title: &str, exe: &str) -> Option<&'a NowPlaying> {
    let title = title.to_lowercase();
    let mut fits = list.iter().filter(|n| {
        let t = n.title.trim().to_lowercase();
        // AIMP has one window and one track, whatever its title bar says.
        !t.is_empty() && title.contains(&t) || n.id == AIMP && is_app(&n.app, exe)
    });
    let maybe = fits.clone().find(|n| is_app(&n.app, exe));
    maybe.or_else(|| {
        let open = crate::winlist::windows();
        fits.find(|n| !open.iter().any(|w| is_app(&n.app, &w.exe)))
    })
}

/// Brings the playing app forward: its window if it has one (the one showing
/// the song, if it has several), else launches it.
pub fn open_app(np: &NowPlaying) {
    let song = np.title.trim().to_lowercase();
    let wins: Vec<_> = crate::winlist::windows_mru()
        .into_iter()
        .filter(|w| is_app(&np.app, &w.exe))
        .collect();
    let win = wins
        .iter()
        .find(|w| w.title.to_lowercase().contains(&song))
        .or(wins.first());
    match win {
        Some(w) => crate::winlist::activate(w.hwnd),
        None if np.id == AIMP => {
            if let Some(exe) = crate::aimp::exe() {
                crate::apps::open(&exe);
            }
        }
        None => crate::apps::open(&crate::pins::app_target(&np.app)),
    }
}

/// What AIMP plays, or that it closed.
pub fn set_aimp(track: Option<crate::aimp::Track>) {
    if let Some(tx) = worker() {
        let _ = tx.send(Msg::Aimp(track));
    }
}

/// A media button of one player.
pub fn command_to(id: u64, c: Cmd) {
    send(c, Target::Session(id));
}

/// Same as [`open_app`], for a player on screen.
pub fn open(id: u64) {
    if let Some(np) = all().into_iter().find(|n| n.id == id) {
        open_app(&np);
    }
}

/// A media button in Beckon's UI: the current session, else the media key.
pub fn command(c: Cmd) {
    send(c, Target::Current { keys: true });
}

/// A media key no app handled, passed on by the shell hook (Beckon as the
/// shell). Never answered with a media key: that key would come straight
/// back through the shell hook, over and over.
pub fn command_from_key(c: Cmd) {
    send(c, Target::Current { keys: false });
}

fn send(c: Cmd, to: Target) {
    match worker() {
        Some(tx) => {
            let _ = tx.send(Msg::Cmd(c, to));
        }
        None => run_cmd(None, c, matches!(to, Target::Current { keys: true })),
    }
}

thread_local! {
    /// Uploaded covers: art version, device, bitmap.
    static BITMAPS: RefCell<Vec<(u64, usize, ID2D1Bitmap)>> = const { RefCell::new(Vec::new()) };
}

/// The button that plays or pauses: what a press does next.
pub fn play_glyph(playing: bool) -> char {
    if playing {
        '\u{E769}'
    } else {
        '\u{E768}'
    }
}

/// Draws a player's cover art in `r`, or a music note while it has none.
pub fn draw_art(
    p: &crate::render::Painter,
    r: crate::render::RectF,
    version: u64,
    theme: &crate::theme::Theme,
) {
    match art(version) {
        Some(b) => p.bitmap(&b, r, 1.0),
        None => {
            p.fill_round_rect(r, 6.0, theme.text_dim.with_alpha(0.2));
            p.glyph('\u{E8D6}', r, 16.0, theme.text_dim);
        }
    }
}

/// A player's cover art as a Direct2D bitmap, for the UI thread.
pub fn art(version: u64) -> Option<ID2D1Bitmap> {
    if version == 0 {
        return None;
    }
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    if let Some(b) = BITMAPS.with(|c| {
        c.borrow()
            .iter()
            .find(|(v, g, _)| *v == version && *g == gfx_id)
            .map(|(_, _, b)| b.clone())
    }) {
        return Some(b);
    }
    let arts = ART.lock().ok()?;
    // Forget covers that are no longer shown.
    BITMAPS.with(|c| {
        c.borrow_mut()
            .retain(|(v, g, _)| *g == gfx_id && arts.iter().any(|a| a.version == *v))
    });
    let a = arts.iter().find(|a| a.version == version)?;
    let b = gfx.bitmap_from_bgra(a.width, a.height, &a.pixels)?;
    BITMAPS.with(|c| c.borrow_mut().push((version, gfx_id, b.clone())));
    Some(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(id: u64, title: &str, playing: bool, current: bool) -> NowPlaying {
        NowPlaying {
            id,
            title: title.into(),
            app: "Spotify.exe".into(),
            playing,
            current,
            ..Default::default()
        }
    }

    fn ids(list: &[NowPlaying]) -> Vec<u64> {
        list.iter().map(|n| n.id).collect()
    }

    #[test]
    fn playing_goes_first() {
        let list = shown(
            [
                np(1, "a", false, true),
                np(2, "b", true, false),
                np(3, "c", false, false),
                np(4, "d", true, false),
            ]
            .into_iter(),
        );
        assert_eq!(ids(&list), [2, 4, 1, 3]);
    }

    #[test]
    fn untitled_media_shows_only_while_playing() {
        let list = shown([np(1, "", true, false), np(2, " ", false, true)].into_iter());
        assert_eq!(ids(&list), [1]);
        assert_eq!(list[0].title, "Spotify");
    }

    #[test]
    fn an_open_list_keeps_its_order() {
        let mut o = Order(vec![1, 2]);
        // 1 was paused and 3 started since.
        let list = vec![
            np(2, "b", true, false),
            np(3, "c", true, false),
            np(1, "a", false, false),
        ];
        assert_eq!(ids(&o.arrange(list)), [1, 2, 3]);
        // 2 ended.
        let list = vec![np(3, "c", true, false), np(1, "a", false, false)];
        assert_eq!(ids(&o.arrange(list)), [1, 3]);
    }

    #[test]
    fn sessions_keep_their_place() {
        let s = |p: usize, a: &str| (p, a.to_string());
        let old = [s(1, "A"), s(2, "A"), s(3, "B")];
        // Same objects, reordered.
        assert_eq!(continues(&old, &[s(3, "B"), s(2, "A")]), [Some(2), Some(1)]);
        // A new object for a session of the same app, and a new app.
        assert_eq!(
            continues(&old, &[s(9, "A"), s(1, "A"), s(8, "C")]),
            [Some(1), Some(0), None]
        );
    }

    #[test]
    fn app_names() {
        assert_eq!(app_label("Spotify.exe"), "Spotify");
        assert_eq!(
            app_label("Microsoft.ZuneMusic_8wekyb3d8bbwe!App"),
            "ZuneMusic"
        );
        assert_eq!(
            app_label("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(app_label(""), "Unknown app");
        assert!(is_app("Brave", "brave.exe"));
        assert!(!is_app("Spotify.exe", "brave.exe"));
    }
}
