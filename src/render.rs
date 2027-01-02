//! GPU rendering: Direct3D 11 device -> Direct2D device context -> DXGI
//! composition swap chain -> DirectComposition visual on the window.
//! Windows using this must have WS_EX_NOREDIRECTIONBITMAP so that the
//! per-pixel alpha we draw is what the user sees.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

mod highlight;
pub use highlight::Mark;

/// Shared GPU objects, one set per UI thread.
pub struct Gfx {
    d3d: ID3D11Device,
    dxgi_factory: IDXGIFactory2,
    pub dc: ID2D1DeviceContext,
    dcomp: IDCompositionDevice,
    pub dwrite: IDWriteFactory,
    formats: RefCell<HashMap<(u32, u32, bool), IDWriteTextFormat>>,
    /// One brush for all solid fills; its color is set per shape.
    brush: RefCell<Option<ID2D1SolidColorBrush>>,
    /// Text widths already measured, by format and text (a text layout per
    /// measure is the most expensive part of a bar paint otherwise).
    measured: RefCell<HashMap<(usize, String), f32>>,
    /// Texts already broken into lines, by format, width, most lines and text.
    wrapped: RefCell<HashMap<(usize, u32, usize, String), Lines>>,
}

/// The lines of a longer text (see `wrap`).
pub type Lines = std::rc::Rc<[String]>;

thread_local! {
    static GFX: RefCell<Option<std::rc::Rc<Gfx>>> = const { RefCell::new(None) };
}

/// The shared graphics objects, created on first use. None if no GPU path works at all.
pub fn gfx() -> Option<std::rc::Rc<Gfx>> {
    GFX.with(|g| {
        let mut g = g.borrow_mut();
        if g.is_none() {
            match Gfx::new() {
                Ok(x) => *g = Some(std::rc::Rc::new(x)),
                Err(e) => tracing::error!("graphics init failed: {e}"),
            }
        }
        g.clone()
    })
}

/// Drops the shared objects after a device loss; the next `gfx()` recreates
/// them. Every window calls this when its own drawing fails, so it only acts
/// when the current device is really gone: a window still drawing on an older,
/// already-replaced device must not throw away the fresh one (that made the
/// windows take turns resetting each other after a GPU reset).
pub fn reset_gfx() {
    GFX.with(|g| {
        let mut g = g.borrow_mut();
        let gone = g.as_ref().is_some_and(|x| {
            LOST.with(|l| l.replace(false)) || unsafe { x.d3d.GetDeviceRemovedReason() }.is_err()
        });
        if gone {
            tracing::warn!("graphics device lost; making a new one");
            *g = None;
        }
    });
}

thread_local! {
    /// Set when drawing on the current device failed in a way that needs a new
    /// device, even if Direct3D doesn't report it removed.
    static LOST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Errors after which the whole device has to be made again.
fn is_device_loss(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == windows::Win32::Foundation::D2DERR_RECREATE_TARGET
}

fn create_d3d(kind: D3D_DRIVER_TYPE) -> windows::core::Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    device.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
}

/// For a bitmap that is drawn on.
const OPTIONS_TARGET: D2D1_BITMAP_OPTIONS =
    D2D1_BITMAP_OPTIONS(D2D1_BITMAP_OPTIONS_TARGET.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0);

/// The properties of a bitmap with premultiplied BGRA pixels.
fn bitmap_props(dpi: f32, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi,
        dpiY: dpi,
        bitmapOptions: options,
        ..Default::default()
    }
}

impl Gfx {
    /// A bitmap from premultiplied BGRA pixels, rows top to bottom.
    pub fn bitmap_from_bgra(&self, width: u32, height: u32, pixels: &[u8]) -> Option<ID2D1Bitmap> {
        let props = bitmap_props(96.0, D2D1_BITMAP_OPTIONS_NONE);
        unsafe {
            self.dc
                .CreateBitmap(
                    D2D_SIZE_U { width, height },
                    Some(pixels.as_ptr() as *const _),
                    width * 4,
                    &props,
                )
                .ok()?
                .cast()
                .ok()
        }
    }

    fn new() -> windows::core::Result<Gfx> {
        unsafe {
            let d3d = create_d3d(D3D_DRIVER_TYPE_HARDWARE)
                .or_else(|_| create_d3d(D3D_DRIVER_TYPE_WARP))?;
            let dxgi_device: IDXGIDevice = d3d.cast()?;
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
            let dc = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let dxgi_factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let dcomp = DCompositionCreateDevice(&dxgi_device);
            // Wine has no compositor, and `picture` needs none.
            #[cfg(test)]
            let dcomp =
                dcomp.or_else(|_| Ok::<_, windows::core::Error>(picture::stand_in(&dwrite)));
            let dcomp: IDCompositionDevice = dcomp?;
            Ok(Gfx {
                d3d,
                dxgi_factory,
                dc,
                dcomp,
                dwrite,
                formats: RefCell::new(HashMap::new()),
                brush: RefCell::new(None),
                measured: RefCell::new(HashMap::new()),
                wrapped: RefCell::new(HashMap::new()),
            })
        }
    }

    /// A compositor animation of one number.
    fn animation(
        &self,
        from: f32,
        to: f32,
        ms: u32,
        curve: crate::anim::Curve,
    ) -> windows::core::Result<IDCompositionAnimation> {
        self.animation_from(from, from, to, ms, curve)
    }

    /// Like `animation`, but what it moves is at `before` until it starts.
    fn animation_from(
        &self,
        before: f32,
        from: f32,
        to: f32,
        ms: u32,
        curve: crate::anim::Curve,
    ) -> windows::core::Result<IDCompositionAnimation> {
        let secs = ms.max(1) as f32 / 1000.0;
        let (t1, t2, t3) = curve.factors(to - from, secs);
        unsafe {
            let a = self.dcomp.CreateAnimation()?;
            a.AddCubic(0.0, before, 0.0, 0.0, 0.0)?;
            a.AddCubic(LEAD, from, t1, t2, t3)?;
            a.End(LEAD + secs as f64, to)?;
            Ok(a)
        }
    }

    /// A cached text format. `size` is in DIPs (before the user's text scale).
    pub fn text_format(&self, size: f32, weight: u32, center: bool) -> Option<IDWriteTextFormat> {
        self.format_for(size, weight, center, false)
    }

    /// Like `text_format`, but for the Windows 11 icon font when `icons` is set.
    fn format_for(
        &self,
        size: f32,
        weight: u32,
        center: bool,
        icons: bool,
    ) -> Option<IDWriteTextFormat> {
        let size = size * text_scale();
        let key = (
            (size * 10.0) as u32,
            weight | if icons { 1 << 16 } else { 0 },
            center,
        );
        if let Some(f) = self.formats.borrow().get(&key) {
            return Some(f.clone());
        }
        let make = |family: &str| unsafe {
            self.dwrite.CreateTextFormat(
                &HSTRING::from(family),
                None,
                DWRITE_FONT_WEIGHT(weight as i32),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                &HSTRING::from(""),
            )
        };
        let f = if icons {
            make("Segoe Fluent Icons").or_else(|_| make("Segoe MDL2 Assets"))
        } else {
            make("Segoe UI Variable Text").or_else(|_| make("Segoe UI"))
        }
        .ok()?;
        unsafe {
            let _ = f.SetTextAlignment(if center {
                DWRITE_TEXT_ALIGNMENT_CENTER
            } else {
                DWRITE_TEXT_ALIGNMENT_LEADING
            });
            let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            let trim = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            let sign = self.dwrite.CreateEllipsisTrimmingSign(&f).ok();
            let _ = f.SetTrimming(&trim, sign.as_ref());
        }
        self.formats.borrow_mut().insert(key, f.clone());
        Some(f)
    }

    /// Width in DIPs of `text` in `format` (unconstrained).
    pub fn measure(&self, text: &str, format: &IDWriteTextFormat) -> f32 {
        // Formats are cached for the session, so their address names them.
        let key = (format.as_raw() as usize, text.to_string());
        if let Some(w) = self.measured.borrow().get(&key) {
            return *w;
        }
        let w: Vec<u16> = text.encode_utf16().collect();
        let width = unsafe {
            match self.dwrite.CreateTextLayout(&w, format, 10_000.0, 1_000.0) {
                Ok(layout) => {
                    let mut m = DWRITE_TEXT_METRICS::default();
                    if layout.GetMetrics(&mut m).is_ok() {
                        m.widthIncludingTrailingWhitespace
                    } else {
                        0.0
                    }
                }
                Err(_) => 0.0,
            }
        };
        let mut cache = self.measured.borrow_mut();
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(key, width);
        width
    }

    /// `text` in at most `most` lines of `width` DIPs (see `wrap`).
    fn wrap(&self, text: &str, format: &IDWriteTextFormat, width: f32, most: usize) -> Lines {
        let key = (format.as_raw() as usize, width as u32, most, text.into());
        if let Some(l) = self.wrapped.borrow().get(&key) {
            return l.clone();
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        let lengths = unsafe {
            self.dwrite
                .CreateTextLayout(&units, format, width - 1.0, 10_000.0)
                .and_then(|layout| {
                    layout.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
                    let mut n = 0u32;
                    // Too little room is an error, but says how much it needs.
                    let _ = layout.GetLineMetrics(None, &mut n);
                    let mut lines = vec![DWRITE_LINE_METRICS::default(); n as usize];
                    layout.GetLineMetrics(Some(&mut lines), &mut n)?;
                    Ok(lines.iter().map(|l| l.length as usize).collect())
                })
                .unwrap_or_else(|_| vec![units.len()])
        };
        let lines: Lines = cut_lines(&units, &lengths, most).into();
        let mut cache = self.wrapped.borrow_mut();
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(key, lines.clone());
        lines
    }
}

/// Width in DIPs of `text` on one line.
pub fn measure(text: &str, size: f32, weight: u32) -> f32 {
    gfx()
        .and_then(|g| Some(g.measure(text, &g.text_format(size, weight, false)?)))
        .unwrap_or(0.0)
}

/// Breaks `text` into at most `most` lines of `width` DIPs, for `Painter::text`
/// to draw one by one. The last holds all that is left, to be trimmed there.
pub fn wrap(text: &str, size: f32, weight: u32, width: f32, most: usize) -> Lines {
    gfx()
        .and_then(|g| {
            let format = g.text_format(size, weight, false)?;
            Some(g.wrap(text, &format, width, most))
        })
        .unwrap_or_else(|| [text.to_string()].into())
}

/// The lines of these UTF-16 `units`, `lengths` long each.
fn cut_lines(units: &[u16], lengths: &[usize], most: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = units;
    for (i, len) in lengths.iter().enumerate() {
        let last = i + 1 >= most;
        let end = if last { rest.len() } else { *len };
        let (line, after) = rest.split_at(end.min(rest.len()));
        let line = String::from_utf16_lossy(line);
        // What is left can have line breaks of its own.
        lines.push(line.split_whitespace().collect::<Vec<_>>().join(" "));
        rest = after;
        if last {
            break;
        }
    }
    lines.retain(|l| !l.is_empty());
    lines
}

/// How long an animation holds its first value, in seconds, so that a frame
/// drawn right as it starts, or a little before, doesn't show another one.
const LEAD: f64 = 0.001;
/// So far below its place that a drawing is outside every window.
const AWAY: f32 = 30_000.0;

#[derive(Default)]
struct Fade {
    group: std::cell::OnceCell<IDCompositionEffectGroup>,
    /// The drawing is out of sight (`Motion::away`).
    away: std::cell::Cell<bool>,
    /// The last fade, to go on from where it is.
    run: std::cell::Cell<Option<crate::anim::Run>>,
}

/// Moves and fades a surface's drawing as a whole. The compositor does the
/// work, so a panel comes up smoothly while it is still filling itself in.
#[derive(Clone)]
pub struct Motion {
    gfx: std::rc::Rc<Gfx>,
    content: IDCompositionVisual,
    fade: std::rc::Rc<Fade>,
}

impl Motion {
    fn group(&self) -> windows::core::Result<&IDCompositionEffectGroup> {
        if let Some(g) = self.fade.group.get() {
            return Ok(g);
        }
        let g = unsafe {
            let g = self.gfx.dcomp.CreateEffectGroup()?;
            self.content.SetEffect(&g)?;
            g
        };
        Ok(self.fade.group.get_or_init(|| g))
    }

    /// Puts the drawing `dy` pixels below its place, at this opacity.
    pub fn set(&self, opacity: f32, dy: f32) {
        self.fade.away.set(dy == AWAY);
        self.fade.run.set(Some(crate::anim::Run::new(
            opacity,
            opacity,
            0,
            crate::anim::Curve::Out,
        )));
        let done = || unsafe {
            // A drawing that never faded needs no effect to stay as it is.
            if opacity < 1.0 || self.fade.group.get().is_some() {
                self.group()?.SetOpacity2(opacity)?;
            }
            self.content.SetOffsetY2(dy)?;
            self.gfx.dcomp.Commit()
        };
        if let Err(e) = done() {
            tracing::warn!("fade failed: {e}");
        }
    }

    /// Out of sight until it enters. Opacity alone doesn't do: on a screen that
    /// had been still for a while, a panel was seen in full for a frame, right
    /// before it started to fade in, but where it had been put.
    pub fn away(&self) {
        self.set(0.0, AWAY);
    }

    /// Fades in, from wherever its fade is. A drawing that is away also moves
    /// up into place, from `dy` pixels below it.
    pub fn enter(&self, dy: f32, ms: u32) {
        let curve = crate::anim::Curve::Out;
        let away = self.fade.away.take();
        let started = self.fade_to(1.0, ms).and_then(|()| unsafe {
            if away {
                let a = self.gfx.animation_from(AWAY, dy, 0.0, ms, curve)?;
                self.content.SetOffsetY(&a)?;
            }
            self.gfx.dcomp.Commit()
        });
        if let Err(e) = started {
            tracing::warn!("fade in failed: {e}");
            self.set(1.0, 0.0);
        }
    }

    /// Fades out from where it is.
    pub fn fade_out(&self, ms: u32) {
        let started = self
            .fade_to(0.0, ms)
            .and_then(|()| unsafe { self.gfx.dcomp.Commit() });
        if let Err(e) = started {
            tracing::warn!("fade out failed: {e}");
        }
    }

    /// Out of sight for as long as its window is hidden. This reaches the
    /// screen a frame before or after the window does, so a window that is
    /// shown again must not still have its last drawing on it in full.
    pub fn rest(&self) {
        if crate::anim::enabled() && !self.fade.away.get() {
            self.away();
        }
    }

    /// Whether it is fading out, or has.
    pub fn leaving(&self) -> bool {
        self.fade.run.get().is_some_and(|r| r.end() == 0.0)
    }

    fn fade_to(&self, to: f32, ms: u32) -> windows::core::Result<()> {
        let curve = crate::anim::Curve::Out;
        let from = self.fade.run.get().map_or(1.0, |r| r.now());
        let a = self.gfx.animation(from, to, ms, curve)?;
        unsafe { self.group()?.SetOpacity(&a)? };
        self.fade
            .run
            .set(Some(crate::anim::Run::new(from, to, ms, curve)));
        Ok(())
    }
}

/// One window's swap chain and composition visual.
pub struct Surface {
    gfx: std::rc::Rc<Gfx>,
    swap: IDXGISwapChain1,
    _target: IDCompositionTarget,
    /// Clips to the window (never beyond it, whatever the content's offset).
    root: IDCompositionVisual,
    /// Holds the drawing; offset to slide it within the window.
    content: IDCompositionVisual,
    /// How the drawing as a whole fades (made when it first does).
    fade: std::rc::Rc<Fade>,
    highlights: RefCell<highlight::Highlights>,
    width: u32,
    height: u32,
    /// Direct2D's view of the back buffer, made once (and again after a
    /// resize or DPI change) instead of every frame.
    target: RefCell<Option<(ID2D1Bitmap1, u32)>>,
    /// Set by `defer_present`: `draw` leaves the frame for `present`.
    defer: std::cell::Cell<bool>,
    /// A frame is drawn and waits for `present`.
    pending: std::cell::Cell<bool>,
    /// A full frame was shown since the buffers were made or resized (a
    /// partial present is only valid after one).
    full_shown: std::cell::Cell<bool>,
    /// The window's new size is set on `root` but not committed yet.
    clip_changed: std::cell::Cell<bool>,
    /// When the last frame was handed over, and the part it said had changed
    /// (None = all of it).
    last_present:
        std::cell::Cell<Option<(std::time::Instant, Option<windows::Win32::Foundation::RECT>)>>,
}

impl Surface {
    /// A surface for a panel or pop-up, which `panel::show` brings up: on a
    /// window that is still hidden it starts out of sight (see `Motion::rest`).
    pub fn panel(hwnd: HWND, width: u32, height: u32) -> windows::core::Result<Surface> {
        let hidden = !unsafe { IsWindowVisible(hwnd) }.as_bool();
        Surface::make(hwnd, width, height, hidden && crate::anim::enabled())
    }

    pub fn new(hwnd: HWND, width: u32, height: u32) -> windows::core::Result<Surface> {
        Surface::make(hwnd, width, height, false)
    }

    fn make(hwnd: HWND, width: u32, height: u32, unseen: bool) -> windows::core::Result<Surface> {
        let gfx = gfx().ok_or_else(|| {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
        })?;
        let (width, height) = (width.max(1), height.max(1));
        unsafe {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            };
            let swap = gfx
                .dxgi_factory
                .CreateSwapChainForComposition(&gfx.d3d, &desc, None)?;
            let target = gfx.dcomp.CreateTargetForHwnd(hwnd, true)?;
            let root = gfx.dcomp.CreateVisual()?;
            let content = gfx.dcomp.CreateVisual()?;
            content.SetContent(&swap)?;
            root.AddVisual(&content, true, None)?;
            root.SetClip2(&RectF::new(0.0, 0.0, width as f32, height as f32).d2d())?;
            target.SetRoot(&root)?;
            let fade = std::rc::Rc::new(Fade::default());
            let motion = Motion {
                gfx: gfx.clone(),
                content: content.clone(),
                fade: fade.clone(),
            };
            if unseen {
                // Commits all of the above along with it.
                motion.away();
            } else {
                gfx.dcomp.Commit()?;
            }
            Ok(Surface {
                gfx,
                swap,
                _target: target,
                root,
                content,
                fade,
                highlights: Default::default(),
                width,
                height,
                target: RefCell::new(None),
                defer: std::cell::Cell::new(false),
                pending: std::cell::Cell::new(false),
                full_shown: std::cell::Cell::new(false),
                clip_changed: std::cell::Cell::new(false),
                last_present: std::cell::Cell::new(None),
            })
        }
    }

    /// The surface in `slot` at this size: made, resized, or made again if its
    /// graphics device has since been replaced.
    pub fn fit(
        slot: &mut Option<Surface>,
        hwnd: HWND,
        (width, height): (i32, i32),
    ) -> windows::core::Result<()> {
        let (width, height) = (width as u32, height as u32);
        // Dropped first: a window can have only one.
        if let Some(mut s) = slot.take().filter(Surface::is_current) {
            let resized = s.resize(width, height);
            *slot = Some(s);
            resized?;
        }
        if slot.is_none() {
            *slot = Some(Surface::panel(hwnd, width, height)?);
        }
        Ok(())
    }

    /// Shrinks the drawing buffers of a hidden window to 1x1 (memory back to
    /// the system); `fit` grows them again for the next paint.
    pub fn trim(slot: &mut Option<Surface>, hwnd: HWND) {
        if let (Some(s), false) = (slot, unsafe { IsWindowVisible(hwnd).as_bool() }) {
            let _ = s.resize(1, 1);
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> windows::core::Result<()> {
        let (width, height) = (width.max(1), height.max(1));
        if (width, height) == (self.width, self.height) {
            return Ok(());
        }
        // The buffers can only be resized once nothing refers to them.
        *self.target.borrow_mut() = None;
        self.full_shown.set(false);
        unsafe {
            self.gfx.dc.SetTarget(None);
            self.swap.ResizeBuffers(
                0,
                width,
                height,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
        }
        self.width = width;
        self.height = height;
        unsafe {
            self.root
                .SetClip2(&RectF::new(0.0, 0.0, width as f32, height as f32).d2d())?;
        }
        // Takes effect together with the first frame of the new size: the
        // old frame must not be cut to it.
        self.clip_changed.set(true);
        Ok(())
    }

    /// Moves the drawing by (dx, dy) pixels inside the window; whatever moves
    /// past the window's edge is cut off (used to slide bars in and out without
    /// the window ever leaving its monitor).
    pub fn set_offset(&self, dx: f32, dy: f32) {
        unsafe {
            let _ = self.content.SetOffsetX2(dx);
            let _ = self.content.SetOffsetY2(dy);
            let _ = self.gfx.dcomp.Commit();
        }
    }

    /// Slides the drawing from `from` to `to` pixels below its place, like
    /// `set_offset` but over `ms`. Windows' compositor does the moving, at the
    /// monitor's full rate, whatever this thread is busy with meanwhile.
    pub fn slide_y(&self, from: f32, to: f32, ms: u32, curve: crate::anim::Curve) {
        let started = || unsafe {
            let a = self.gfx.animation(from, to, ms, curve)?;
            self.content.SetOffsetY(&a)?;
            self.gfx.dcomp.Commit()
        };
        if let Err(e) = started() {
            tracing::warn!("slide failed: {e}");
            self.set_offset(0.0, to);
        }
    }

    /// A handle to move and fade the drawing with, without holding on to the
    /// surface (showing a window calls back into code that uses it).
    pub fn motion(&self) -> Motion {
        Motion {
            gfx: self.gfx.clone(),
            content: self.content.clone(),
            fade: self.fade.clone(),
        }
    }

    /// Puts the highlight at `mark`, or takes it away. The compositor lays it
    /// over the drawing and fades it, so nothing is drawn again. Not while
    /// drawing on a surface.
    pub fn highlight(&self, mark: Option<Mark>, scale: f32) {
        let done = self
            .highlights
            .borrow_mut()
            .show(&self.gfx, &self.content, mark, scale);
        if let Err(e) = done {
            tracing::warn!("highlight failed: {e}");
        }
    }

    /// Makes exactly these things pulse, for a few seconds at most.
    pub fn pulse(&self, marks: &[Mark], scale: f32) {
        let done = self
            .highlights
            .borrow_mut()
            .pulse(&self.gfx, &self.content, marks, scale);
        if let Err(e) = done {
            tracing::warn!("pulse failed: {e}");
        }
    }

    /// False once the graphics device this surface was made on has been
    /// replaced (device lost): the surface must be made again.
    pub fn is_current(&self) -> bool {
        gfx().is_some_and(|g| std::rc::Rc::ptr_eq(&g, &self.gfx))
    }

    /// Draws one frame. `dpi` scales DIPs to pixels, so `draw` works in DIPs.
    /// Returns false when the GPU device was lost and everything must be recreated.
    pub fn draw(&self, dpi: f32, draw: impl FnOnce(&Painter)) -> bool {
        if !self.is_current() {
            // Made on a device that has been replaced: drawing on it would mix
            // old and new resources. The owner makes a new surface.
            return false;
        }
        let dc = &self.gfx.dc;
        unsafe {
            let cached = self
                .target
                .borrow()
                .as_ref()
                .filter(|(_, d)| *d == dpi.to_bits())
                .map(|(b, _)| b.clone());
            let bitmap = match cached {
                Some(b) => b,
                None => {
                    // With flip presentation, buffer 0 always names the
                    // buffer to draw next, so one bitmap serves every frame.
                    let surface: IDXGISurface = match self.swap.GetBuffer(0) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::error!("GetBuffer failed: {e}");
                            return false;
                        }
                    };
                    let props = bitmap_props(dpi, OPTIONS_TARGET);
                    match dc.CreateBitmapFromDxgiSurface(&surface, Some(&props)) {
                        Ok(b) => {
                            *self.target.borrow_mut() = Some((b.clone(), dpi.to_bits()));
                            b
                        }
                        Err(e) => {
                            tracing::error!("CreateBitmapFromDxgiSurface failed: {e}");
                            self.note_failure(e.code());
                            return false;
                        }
                    }
                }
            };
            dc.SetTarget(&bitmap);
            dc.SetDpi(dpi, dpi);
            dc.BeginDraw();
            dc.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            draw(&Painter {
                gfx: &self.gfx,
                opacity: std::cell::Cell::new(1.0),
            });
            let end = dc.EndDraw(None, None);
            dc.SetTarget(None);
            if let Err(e) = end {
                tracing::error!("EndDraw failed: {e}");
                self.note_failure(e.code());
                return false;
            }
            if self.defer.get() {
                self.pending.set(true);
                return true;
            }
        }
        self.present_frame(None)
    }

    /// Remembers a device loss seen on the current device, for `reset_gfx`.
    fn note_failure(&self, code: windows::core::HRESULT) {
        if is_device_loss(code) && self.is_current() {
            LOST.with(|l| l.set(true));
        }
    }

    /// Makes `draw` keep its frame until `present` (for callers that only know
    /// what changed after drawing).
    pub fn defer_present(&self, on: bool) {
        self.defer.set(on);
    }

    /// Shows the frame `draw` left (if any). `dirty`, in pixels, tells the
    /// compositor that only that part changed; the whole frame is drawn either way.
    pub fn present(&self, dirty: Option<windows::Win32::Foundation::RECT>) -> bool {
        if !self.pending.replace(false) {
            return true;
        }
        self.present_frame(dirty)
    }

    fn present_frame(&self, dirty: Option<windows::Win32::Foundation::RECT>) -> bool {
        let dirty = dirty
            .filter(|_| self.full_shown.get())
            .map(|r| windows::Win32::Foundation::RECT {
                left: r.left.clamp(0, self.width as i32),
                top: r.top.clamp(0, self.height as i32),
                right: r.right.clamp(0, self.width as i32),
                bottom: r.bottom.clamp(0, self.height as i32),
            })
            .filter(|r| r.right > r.left && r.bottom > r.top);
        // This is the thread that answers the mouse and the keyboard, so a
        // frame doesn't wait for the monitor (sync interval 0: the compositor
        // still shows whole frames only, and a newer frame replaces one not
        // shown yet). Frames in quick succession (dragging a slider with a
        // fast mouse) do wait, or they would be drawn far more often than
        // the monitor can show them.
        let since = self.last_present.get().map(|(t, _)| t.elapsed());
        let sync = u32::from(since.is_some_and(|d| d < MIN_FRAME));
        // The frame before this one may be the one replaced: what changed in
        // it still has to reach the screen.
        let dirty = match (dirty, self.last_present.get()) {
            (Some(r), Some((t, last))) if t.elapsed() < MAYBE_UNSHOWN => last.map(|l| union(r, l)),
            (d, _) => d,
        };
        let hr = unsafe {
            match dirty.as_ref() {
                Some(r) => {
                    let params = DXGI_PRESENT_PARAMETERS {
                        DirtyRectsCount: 1,
                        pDirtyRects: r as *const _ as *mut _,
                        pScrollRect: std::ptr::null_mut(),
                        pScrollOffset: std::ptr::null_mut(),
                    };
                    self.swap.Present1(sync, DXGI_PRESENT(0), &params)
                }
                None => self.swap.Present(sync, DXGI_PRESENT(0)),
            }
        };
        if hr.is_err() {
            tracing::error!("Present failed: {hr:?}");
            self.note_failure(hr);
            return false;
        }
        if dirty.is_none() {
            self.full_shown.set(true);
        }
        if self.clip_changed.replace(false) {
            let _ = unsafe { self.gfx.dcomp.Commit() };
        }
        self.last_present
            .set(Some((std::time::Instant::now(), dirty)));
        true
    }
}

/// Frames closer together than this wait for the monitor.
const MIN_FRAME: std::time::Duration = std::time::Duration::from_millis(8);
/// A frame this recent may not have reached the screen yet.
const MAYBE_UNSHOWN: std::time::Duration = std::time::Duration::from_millis(60);

/// The smallest rectangle around both.
fn union(
    a: windows::Win32::Foundation::RECT,
    b: windows::Win32::Foundation::RECT,
) -> windows::Win32::Foundation::RECT {
    windows::Win32::Foundation::RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba(pub f32, pub f32, pub f32, pub f32);

impl Rgba {
    pub fn hex(rgb: u32, a: f32) -> Rgba {
        Rgba(
            ((rgb >> 16) & 0xFF) as f32 / 255.0,
            ((rgb >> 8) & 0xFF) as f32 / 255.0,
            (rgb & 0xFF) as f32 / 255.0,
            a,
        )
    }
    pub fn with_alpha(self, a: f32) -> Rgba {
        Rgba(self.0, self.1, self.2, a)
    }
    /// The same colour with its alpha scaled by `f` (fainter, never lighter).
    pub fn fade(self, f: f32) -> Rgba {
        Rgba(self.0, self.1, self.2, self.3 * f)
    }
    fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.0,
            g: self.1,
            b: self.2,
            a: self.3,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> RectF {
        RectF { x, y, w, h }
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    /// A square of `size` in the middle.
    pub fn centered(&self, size: f32) -> RectF {
        let (x, y) = ((self.w - size) / 2.0, (self.h - size) / 2.0);
        RectF::new(self.x + x, self.y + y, size, size)
    }
    /// Where it is on the screen, in a window at `origin` with `scale`.
    pub fn to_screen(self, origin: (i32, i32), scale: f32) -> RECT {
        RECT {
            left: origin.0 + (self.x * scale) as i32,
            top: origin.1 + (self.y * scale) as i32,
            right: origin.0 + ((self.x + self.w) * scale) as i32,
            bottom: origin.1 + ((self.y + self.h) * scale) as i32,
        }
    }
    pub fn inset(&self, dx: f32, dy: f32) -> RectF {
        RectF::new(
            self.x + dx,
            self.y + dy,
            (self.w - 2.0 * dx).max(0.0),
            (self.h - 2.0 * dy).max(0.0),
        )
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

thread_local! {
    static UI: std::cell::Cell<(f32, f32, f32)> = const { std::cell::Cell::new((1.0, 1.0, 16.0)) };
}

/// Sets the user's text scale (1.0 = 100%), row density factor and bar icon
/// size, within what Settings offers.
pub fn set_ui(text_scale: f32, density: f32, bar_icon: f32) {
    UI.with(|u| {
        u.set((
            text_scale.clamp(0.8, 1.5),
            density.clamp(0.8, 1.3),
            bar_icon.clamp(12.0, 48.0),
        ))
    });
}

/// Windows' own text size setting (1.0 = 100%).
pub fn windows_text_scale() -> f32 {
    crate::util::reg_dword(
        windows::Win32::System::Registry::HKEY_CURRENT_USER,
        windows::core::w!("Software\\Microsoft\\Accessibility"),
        windows::core::w!("TextScaleFactor"),
    )
    .map_or(1.0, |p| p.clamp(100, 225) as f32 / 100.0)
}

/// How large text is drawn with Beckon's setting at `percent`: on top of
/// Windows' text size, up to what Beckon's panels have room for.
pub fn text_scale_for(percent: u32) -> f32 {
    (percent as f32 / 100.0 * windows_text_scale()).clamp(0.8, 1.5)
}

pub fn text_scale() -> f32 {
    UI.with(|u| u.get().0)
}

/// Multiplier for row heights in menus and lists.
pub fn density() -> f32 {
    UI.with(|u| u.get().1)
}

/// Icon size on the bar, in DIPs.
pub fn bar_icon() -> f32 {
    UI.with(|u| u.get().2)
}

/// Room for one line of text of `size` where it was given `r`: the user's text
/// scale can make a line taller than its place, and clipping it there cut off
/// the bottom of letters like "g". The middle stays where it is.
fn line_box(r: RectF, size: f32) -> RectF {
    // A line of Segoe UI is 1.33 times its size.
    let more = (size * 1.4 - r.h).max(0.0);
    RectF::new(r.x, r.y - more / 2.0, r.w, r.h + more)
}

/// Drawing helpers over the device context, all in DIPs.
pub struct Painter<'a> {
    gfx: &'a Gfx,
    /// Everything drawn is faded by this (see `begin_shift`).
    opacity: std::cell::Cell<f32>,
}

impl Painter<'_> {
    /// Until `end_shift`, draws what belongs in `r` moved, scaled around the
    /// middle of `r` and faded.
    pub fn begin_shift(&self, r: RectF, s: crate::glide::Shift) {
        if s == crate::glide::Shift::NONE {
            return;
        }
        let k = s.scale;
        self.opacity.set(s.opacity.clamp(0.0, 1.0));
        let m = windows_numerics::Matrix3x2 {
            m11: k,
            m12: 0.0,
            m21: 0.0,
            m22: k,
            m31: (r.x + r.w / 2.0) * (1.0 - k) + s.dx,
            m32: (r.y + r.h / 2.0) * (1.0 - k),
        };
        unsafe { self.gfx.dc.SetTransform(&m) };
    }

    pub fn end_shift(&self) {
        self.opacity.set(1.0);
        let m = windows_numerics::Matrix3x2 {
            m11: 1.0,
            m22: 1.0,
            ..Default::default()
        };
        unsafe { self.gfx.dc.SetTransform(&m) };
    }

    /// Draws `what` scaled by `k` around the middle of `r`, on top of a shift
    /// that is in place.
    pub fn scaled(&self, r: RectF, k: f32, what: impl FnOnce()) {
        if k == 1.0 {
            return what();
        }
        let (cx, cy) = ((r.x + r.w / 2.0) * (1.0 - k), (r.y + r.h / 2.0) * (1.0 - k));
        let mut was = windows_numerics::Matrix3x2::default();
        unsafe { self.gfx.dc.GetTransform(&mut was) };
        let m = windows_numerics::Matrix3x2 {
            m11: k * was.m11,
            m12: k * was.m12,
            m21: k * was.m21,
            m22: k * was.m22,
            m31: cx * was.m11 + cy * was.m21 + was.m31,
            m32: cx * was.m12 + cy * was.m22 + was.m32,
        };
        unsafe { self.gfx.dc.SetTransform(&m) };
        what();
        unsafe { self.gfx.dc.SetTransform(&was) };
    }

    fn brush(&self, c: Rgba) -> Option<ID2D1SolidColorBrush> {
        let c = c.fade(self.opacity.get());
        let mut cached = self.gfx.brush.borrow_mut();
        if let Some(b) = cached.as_ref() {
            unsafe { b.SetColor(&c.d2d()) };
            return Some(b.clone());
        }
        let b = unsafe { self.gfx.dc.CreateSolidColorBrush(&c.d2d(), None).ok()? };
        *cached = Some(b.clone());
        Some(b)
    }

    pub fn fill_round_rect(&self, r: RectF, radius: f32, c: Rgba) {
        if let Some(b) = self.brush(c) {
            let rr = D2D1_ROUNDED_RECT {
                rect: r.d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            unsafe { self.gfx.dc.FillRoundedRectangle(&rr, &b) };
        }
    }

    pub fn stroke_round_rect(&self, r: RectF, radius: f32, c: Rgba, width: f32) {
        if let Some(b) = self.brush(c) {
            let half = width / 2.0;
            let rr = D2D1_ROUNDED_RECT {
                rect: r.inset(half, half).d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            unsafe { self.gfx.dc.DrawRoundedRectangle(&rr, &b, width, None) };
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, radius: f32, c: Rgba) {
        if let Some(b) = self.brush(c) {
            let e = D2D1_ELLIPSE {
                point: windows_numerics::Vector2 { x: cx, y: cy },
                radiusX: radius,
                radiusY: radius,
            };
            unsafe { self.gfx.dc.FillEllipse(&e, &b) };
        }
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, radius: f32, c: Rgba, width: f32) {
        if let Some(b) = self.brush(c) {
            let e = D2D1_ELLIPSE {
                point: windows_numerics::Vector2 { x: cx, y: cy },
                radiusX: radius,
                radiusY: radius,
            };
            unsafe { self.gfx.dc.DrawEllipse(&e, &b, width, None) };
        }
    }

    /// Text vertically centered in `r`; trimmed if it does not fit.
    pub fn text(&self, s: &str, r: RectF, size: f32, weight: u32, center: bool, c: Rgba) {
        let (Some(fmt), Some(b)) = (self.gfx.text_format(size, weight, center), self.brush(c))
        else {
            return;
        };
        let w: Vec<u16> = s.encode_utf16().collect();
        let r = line_box(r, size * text_scale());
        self.draw_text(&w, &fmt, r, &b);
    }

    fn draw_text(&self, w: &[u16], fmt: &IDWriteTextFormat, r: RectF, b: &ID2D1SolidColorBrush) {
        unsafe {
            self.gfx.dc.DrawText(
                w,
                fmt,
                &r.d2d(),
                b,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// One icon-font glyph (or `gear::GLYPH`) centered in `r`.
    pub fn glyph(&self, ch: char, r: RectF, size: f32, c: Rgba) {
        if ch == crate::gear::GLYPH {
            if let Some(b) = crate::icons::gear(c, self.px(size)) {
                let (dx, dy) = ((r.w - size) / 2.0, (r.h - size) / 2.0);
                self.bitmap(&b, r.inset(dx, dy), c.3);
            }
            return;
        }
        let (Some(fmt), Some(b)) = (self.gfx.format_for(size, 400, true, true), self.brush(c))
        else {
            return;
        };
        let mut buf = [0u16; 2];
        let w = ch.encode_utf16(&mut buf);
        self.draw_text(w, &fmt, r, &b);
    }

    /// Device pixels per DIP on the target being drawn.
    fn scale(&self) -> f32 {
        let (mut x, mut y) = (96.0f32, 96.0f32);
        unsafe { self.gfx.dc.GetDpi(&mut x, &mut y) };
        (x / 96.0).max(0.25)
    }

    /// How many device pixels `dip` DIPs cover here: the size to load an
    /// icon at so it is drawn 1:1.
    pub fn px(&self, dip: f32) -> u32 {
        (dip * self.scale()).round().max(1.0) as u32
    }

    /// Draws `b` in `r`. Lands on whole device pixels (when the transform is
    /// a plain offset), and an icon loaded at the drawn size is copied 1:1
    /// instead of being resampled, so it stays sharp.
    pub fn bitmap(&self, b: &ID2D1Bitmap, r: RectF, opacity: f32) {
        let opacity = opacity * self.opacity.get();
        let s = self.scale();
        let mut m = windows_numerics::Matrix3x2::default();
        unsafe { self.gfx.dc.GetTransform(&mut m) };
        let plain = m.m11 == 1.0 && m.m22 == 1.0 && m.m12 == 0.0 && m.m21 == 0.0;
        let (mut dest, mut mode) = (r, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC);
        if plain {
            let (wp, hp) = ((r.w * s).round(), (r.h * s).round());
            // Center the rounded size on the original rect, then snap.
            let xp = ((r.x + m.m31) * s + (r.w * s - wp) / 2.0).round();
            let yp = ((r.y + m.m32) * s + (r.h * s - hp) / 2.0).round();
            dest = RectF::new(xp / s - m.m31, yp / s - m.m32, wp / s, hp / s);
            let size = unsafe { b.GetPixelSize() };
            if size.width as f32 == wp && size.height as f32 == hp {
                mode = D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
            } else if (size.width as f32) < wp && (size.height as f32) < hp {
                // A smaller icon (16 px tray icon in a 20 px slot): draw it at
                // its own size, centered, rather than blur it up.
                let (bw, bh) = (size.width as f32, size.height as f32);
                if bw >= wp * 0.75 {
                    let x = (xp + (wp - bw) / 2.0).round();
                    let y = (yp + (hp - bh) / 2.0).round();
                    dest = RectF::new(x / s - m.m31, y / s - m.m32, bw / s, bh / s);
                    mode = D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
                }
            }
        }
        unsafe {
            self.gfx
                .dc
                .DrawBitmap(b, Some(&dest.d2d()), opacity, mode, None, None);
        }
    }

    /// The thumb of a thin scroll bar in `track`, for a list `total` long of
    /// which `view` shows from `at` (any unit). Nothing when all of it shows.
    pub fn scroll_thumb(&self, track: RectF, at: f32, view: f32, total: f32, c: Rgba) {
        if total <= view || view <= 0.0 {
            return;
        }
        let th = (track.h * view / total).max(12.0).min(track.h);
        let y = track.y + (track.h - th) * (at / (total - view)).clamp(0.0, 1.0);
        self.fill_round_rect(RectF::new(track.x, y, track.w, th), track.w / 2.0, c);
    }

    /// Clips drawing to `r` until the matching `pop_clip`.
    pub fn push_clip(&self, r: RectF) {
        unsafe {
            self.gfx
                .dc
                .PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE)
        };
    }

    pub fn pop_clip(&self) {
        unsafe { self.gfx.dc.PopAxisAlignedClip() };
    }

    pub fn measure(&self, s: &str, size: f32, weight: u32) -> f32 {
        self.gfx
            .text_format(size, weight, false)
            .map_or(0.0, |f| self.gfx.measure(s, &f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_holds_the_rest() {
        let units: Vec<u16> = "one two three\nfour five".encode_utf16().collect();
        let lengths = [8, 6, 5, 4];
        assert_eq!(
            cut_lines(&units, &lengths, 9),
            ["one two", "three", "four", "five"]
        );
        assert_eq!(
            cut_lines(&units, &lengths, 2),
            ["one two", "three four five"]
        );
        assert_eq!(cut_lines(&units, &lengths, 1), ["one two three four five"]);
        assert!(cut_lines(&[], &[0], 3).is_empty());
        // Wrong lengths must not panic.
        assert_eq!(cut_lines(&units[..3], &[50, 9], 3), ["one"]);
    }

    #[test]
    fn enlarged_text_is_not_cut() {
        // Room enough: nothing changes.
        let row = RectF::new(4.0, 10.0, 90.0, 36.0);
        assert_eq!(line_box(row, 13.0), row);
        // The media title at 140%: taller, around the same middle.
        let r = line_box(RectF::new(4.0, 7.0, 90.0, 20.0), 13.0 * 1.4);
        assert!(r.h >= 13.0 * 1.4 * 1.33);
        assert!((r.y + r.h / 2.0 - 17.0).abs() < 0.001);
        assert_eq!((r.x, r.w), (4.0, 90.0));
    }
}

/// Draws into a picture instead of a window, to look at what Beckon draws
/// where it can't run: `cargo test pictures -- --ignored`.
#[cfg(test)]
pub mod picture {
    use super::*;

    /// Something in the place of the compositor that is never used.
    pub(super) fn stand_in(other: &IDWriteFactory) -> IDCompositionDevice {
        // SAFETY: only ever released, which every COM object does the same way.
        unsafe { std::mem::transmute::<IDWriteFactory, IDCompositionDevice>(other.clone()) }
    }

    /// Saves what `draw` draws on `w` by `h` DIPs at twice the size, as
    /// `name`.bmp in the folder BECKON_PICTURES names.
    pub fn save(name: &str, (w, h): (f32, f32), back: u32, draw: impl FnOnce(&Painter)) {
        let dir = std::env::var("BECKON_PICTURES").expect("BECKON_PICTURES is a folder");
        let gfx = gfx().expect("graphics");
        let size = D2D_SIZE_U {
            width: (w * 2.0) as u32,
            height: (h * 2.0) as u32,
        };
        let read =
            D2D1_BITMAP_OPTIONS(D2D1_BITMAP_OPTIONS_CPU_READ.0 | D2D1_BITMAP_OPTIONS_CANNOT_DRAW.0);
        let mut pixels = Vec::new();
        unsafe {
            let make = |o| gfx.dc.CreateBitmap(size, None, 0, &bitmap_props(192.0, o));
            let (to, copy) = (make(OPTIONS_TARGET).unwrap(), make(read).unwrap());
            gfx.dc.SetTarget(&to);
            gfx.dc.SetDpi(192.0, 192.0);
            gfx.dc.BeginDraw();
            gfx.dc.Clear(Some(&Rgba::hex(back, 1.0).d2d()));
            draw(&Painter {
                gfx: &gfx,
                opacity: std::cell::Cell::new(1.0),
            });
            gfx.dc.EndDraw(None, None).unwrap();
            gfx.dc.SetTarget(None);
            copy.CopyFromBitmap(None, &to, None).unwrap();
            let map = copy.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            for y in 0..size.height {
                let row = map.bits.add((y * map.pitch) as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(row, size.width as usize * 4));
            }
            copy.Unmap().unwrap();
        }
        // A bitmap file: two headers, then the rows from top to bottom.
        let mut file = b"BM".to_vec();
        for n in [54 + pixels.len() as u32, 0, 54, 40, size.width] {
            file.extend(n.to_le_bytes());
        }
        file.extend((-(size.height as i32)).to_le_bytes());
        for n in [1 | 32 << 16, 0, pixels.len() as u32, 0, 0, 0, 0] {
            file.extend(u32::to_le_bytes(n));
        }
        file.extend(pixels);
        std::fs::write(std::path::Path::new(&dir).join(format!("{name}.bmp")), file).unwrap();
    }
}
