//! What's playing, through Windows' media session API (the same one the
//! Windows volume flyout uses).
//!
//! A worker thread watches the current media session and keeps a snapshot:
//! title, artist, app, play state and cover art (decoded to pixels). When it
//! changes, the worker posts `WM_BECKON_MEDIA` to the main window, which tells
//! the bar and the menus to repaint. Commands go to the worker too, and fall
//! back to the media keys when no app has a session.

use std::cell::RefCell;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};

use windows::core::Interface;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the main window when what's playing changes.
pub const WM_BECKON_MEDIA: u32 = WM_APP + 42;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    /// The app's AUMID, e.g. "Spotify.exe" or "MSEdge".
    pub app: String,
    pub playing: bool,
    /// Bumped whenever the cover art changes.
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

static STATE: Mutex<Option<NowPlaying>> = Mutex::new(None);
static ART: Mutex<Option<Art>> = Mutex::new(None);
static WORKER: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    PlayPause,
    Next,
    Previous,
}

enum Msg {
    Refresh,
    /// A command, and whether a media key may be sent when no session takes it.
    Cmd(Cmd, bool),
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
    let _ = std::thread::Builder::new()
        .name("beckon-media".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let manager = match GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                .and_then(|op| op.join())
            {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!("media sessions unavailable: {e}");
                    return;
                }
            };
            let tx2 = tx.clone();
            let _ = manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                let _ = tx2.send(Msg::Refresh);
                Ok(())
            }));
            let mut watched: Option<(GlobalSystemMediaTransportControlsSession, i64, i64)> = None;
            let mut art_version = 0u64;
            let mut last_art_key = String::new();
            let _ = tx.send(Msg::Refresh);
            while let Ok(msg) = rx.recv() {
                let session = manager.GetCurrentSession().ok();
                match msg {
                    Msg::Cmd(c, keys) => {
                        run_cmd(session.as_ref(), c, keys);
                        continue;
                    }
                    Msg::Refresh => {}
                }
                // Drain repeated refreshes.
                let mut pending_cmds = Vec::new();
                while let Ok(m) = rx.try_recv() {
                    if let Msg::Cmd(c, keys) = m {
                        pending_cmds.push((c, keys));
                    }
                }
                for (c, keys) in pending_cmds {
                    run_cmd(session.as_ref(), c, keys);
                }
                // Follow the current session's own events.
                let same = match (&watched, &session) {
                    (Some((w, _, _)), Some(s)) => w.as_raw() == s.as_raw() || w == s,
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    if let Some((w, a, b)) = watched.take() {
                        let _ = w.RemoveMediaPropertiesChanged(a);
                        let _ = w.RemovePlaybackInfoChanged(b);
                    }
                    if let Some(s) = &session {
                        let t1 = tx.clone();
                        let t2 = tx.clone();
                        let a = s
                            .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                                let _ = t1.send(Msg::Refresh);
                                Ok(())
                            }))
                            .unwrap_or(0);
                        let b = s
                            .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                                let _ = t2.send(Msg::Refresh);
                                Ok(())
                            }))
                            .unwrap_or(0);
                        watched = Some((s.clone(), a, b));
                    }
                }
                let snap = session.as_ref().and_then(|s| {
                    let props = s.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
                    let title = props
                        .Title()
                        .map(|h| String::from_utf16_lossy(&h))
                        .unwrap_or_default();
                    let artist = props
                        .Artist()
                        .map(|h| String::from_utf16_lossy(&h))
                        .unwrap_or_default();
                    let app = s
                        .SourceAppUserModelId()
                        .map(|h| String::from_utf16_lossy(&h))
                        .unwrap_or_default();
                    let playing = s
                        .GetPlaybackInfo()
                        .and_then(|i| i.PlaybackStatus())
                        .is_ok_and(|st| {
                            st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                        });
                    let key = format!("{app}|{title}|{artist}");
                    if key != last_art_key {
                        last_art_key = key;
                        art_version += 1;
                        let art = props
                            .Thumbnail()
                            .ok()
                            .and_then(|t| decode_art(&t).ok())
                            .map(|(w, h, px)| Art {
                                version: art_version,
                                width: w,
                                height: h,
                                pixels: px,
                            });
                        if let Ok(mut a) = ART.lock() {
                            *a = art;
                        }
                    }
                    if title.is_empty() && artist.is_empty() {
                        return None;
                    }
                    Some(NowPlaying {
                        title,
                        artist,
                        app,
                        playing,
                        art_version,
                    })
                });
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

/// Sends `c` to the current session. Without one (or if it refuses), presses
/// the media key instead when `keys` is set.
fn run_cmd(session: Option<&GlobalSystemMediaTransportControlsSession>, c: Cmd, keys: bool) {
    let ok = session
        .and_then(|s| {
            let op = match c {
                Cmd::PlayPause => s.TryTogglePlayPauseAsync(),
                Cmd::Next => s.TrySkipNextAsync(),
                Cmd::Previous => s.TrySkipPreviousAsync(),
            };
            op.ok()?.join().ok()
        })
        .unwrap_or(false);
    if !ok && keys {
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
    unsafe {
        let stream = t.OpenReadAsync()?.join()?;
        let istream: IStream = CreateStreamOverRandomAccessStream(&stream)?;
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let dec = wic.CreateDecoderFromStream(
            &istream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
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

/// What's playing now, if anything.
pub fn now() -> Option<NowPlaying> {
    STATE.lock().ok()?.clone()
}

/// Brings the playing app forward: its window if it has one, else launches it.
pub fn open_app(aumid: &str) {
    let key = aumid.trim_end_matches(".exe").to_lowercase();
    let win = crate::winlist::windows_mru().into_iter().find(|w| {
        let exe = w.exe.trim_end_matches(".exe").to_lowercase();
        !exe.is_empty() && (key == exe || key.contains(&exe))
    });
    match win {
        Some(w) => crate::winlist::activate(w.hwnd),
        None => crate::apps::open(&format!("shell:AppsFolder\\{aumid}")),
    }
}

/// A media button in Beckon's UI: the current session, else the media key.
pub fn command(c: Cmd) {
    send(c, true);
}

/// A media key no app handled, passed on by the shell hook (Beckon as the
/// shell). Never answered with a media key: that key would come straight
/// back through the shell hook, over and over.
pub fn command_from_key(c: Cmd) {
    send(c, false);
}

fn send(c: Cmd, keys: bool) {
    match worker() {
        Some(tx) => {
            let _ = tx.send(Msg::Cmd(c, keys));
        }
        None => run_cmd(None, c, keys),
    }
}

thread_local! {
    static ART_BITMAP: RefCell<Option<(u64, usize, ID2D1Bitmap)>> = const { RefCell::new(None) };
}

/// The cover art as a Direct2D bitmap, for the UI thread.
pub fn art() -> Option<ID2D1Bitmap> {
    let gfx = crate::render::gfx()?;
    let gfx_id = std::rc::Rc::as_ptr(&gfx) as usize;
    let a = ART.lock().ok()?;
    let a = a.as_ref()?;
    if let Some(b) = ART_BITMAP.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(v, g, _)| *v == a.version && *g == gfx_id)
            .map(|(_, _, b)| b.clone())
    }) {
        return Some(b);
    }
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    };
    let b: ID2D1Bitmap = unsafe {
        gfx.dc
            .CreateBitmap(
                D2D_SIZE_U {
                    width: a.width,
                    height: a.height,
                },
                Some(a.pixels.as_ptr() as *const _),
                a.width * 4,
                &props,
            )
            .ok()?
            .cast()
            .ok()?
    };
    ART_BITMAP.with(|c| *c.borrow_mut() = Some((a.version, gfx_id, b.clone())));
    Some(b)
}
