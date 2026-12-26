//! Which wallpaper goes where, and its pixels at each monitor's size.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use windows::core::{Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, GENERIC_READ, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateDIBSection, DeleteObject, GetSysColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    COLOR_BACKGROUND, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::UI::Shell::{
    DesktopWallpaper, IDesktopWallpaper, DESKTOP_WALLPAPER_POSITION, DWPOS_CENTER, DWPOS_FILL,
    DWPOS_FIT, DWPOS_SPAN, DWPOS_STRETCH, DWPOS_TILE,
};

/// Windows' "Choose a fit".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    Fill,
    /// "Fit" in Settings: all of the picture, with borders.
    Whole,
    Stretch,
    Tile,
    Center,
    Span,
}

impl Fit {
    fn from_windows(p: DESKTOP_WALLPAPER_POSITION) -> Fit {
        match p {
            DWPOS_CENTER => Fit::Center,
            DWPOS_TILE => Fit::Tile,
            DWPOS_STRETCH => Fit::Stretch,
            DWPOS_FIT => Fit::Whole,
            DWPOS_SPAN => Fit::Span,
            DWPOS_FILL => Fit::Fill,
            _ => Fit::Fill,
        }
    }

    /// From the registry's WallpaperStyle and TileWallpaper.
    fn from_registry(style: &str, tile: &str) -> Fit {
        match (style.trim(), tile.trim()) {
            ("0", "1") => Fit::Tile,
            ("0", _) => Fit::Center,
            ("2", _) => Fit::Stretch,
            ("6", _) => Fit::Whole,
            ("22", _) => Fit::Span,
            _ => Fit::Fill,
        }
    }
}

/// What one monitor shows. Two equal plans look the same on screen.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub monitor: RECT,
    /// The picture and its modified time; None is the plain color.
    pub file: Option<(PathBuf, Option<std::time::SystemTime>)>,
    pub fit: Fit,
    /// Everything the picture is fitted to: the monitor, or all of them (Span).
    pub area: RECT,
    /// 0x00BBGGRR, as Windows has it.
    pub color: u32,
}

fn take_string(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Where Windows keeps its copies of the current wallpapers.
fn themes() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\Themes"))
}

/// The copy of the current wallpaper, for when the original file is gone
/// (deleted, or on a drive that isn't there).
fn windows_copy() -> Option<PathBuf> {
    let p = themes()?.join("TranscodedWallpaper");
    p.is_file().then_some(p)
}

/// What every monitor should show: the picture chosen for it in Beckon's
/// settings (`own`, by the monitor's name), or else according to Windows.
pub fn plans(virtual_screen: RECT, own: &BTreeMap<String, String>) -> Vec<Plan> {
    let monitors = crate::monitors::all();
    let found = from_windows().unwrap_or_else(|e| {
        // Only Explorer answers this. What it saved is still there.
        tracing::debug!("asking Windows for the wallpaper failed ({e}); using the registry");
        from_registry()
    });
    monitors
        .into_iter()
        .map(|m| {
            let name = crate::monitors::device_path(m.handle);
            let mine = name
                .as_deref()
                .and_then(|n| own.get(n))
                .map(PathBuf::from)
                .filter(|p| p.is_file());
            let fit = found.fit;
            Plan {
                monitor: m.rect,
                file: mine
                    .or_else(|| found.picture_for(name.as_deref()))
                    .map(|p| {
                        let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                        (p, t)
                    }),
                fit,
                area: if fit == Fit::Span {
                    virtual_screen
                } else {
                    m.rect
                },
                color: found.color,
            }
        })
        .collect()
}

/// Windows' wallpaper settings.
struct Found {
    /// The picture of a monitor, by its name, and Windows' copy of it.
    by_monitor: Vec<(String, PathBuf, Option<PathBuf>)>,
    /// For monitors without their own.
    all: Option<PathBuf>,
    fit: Fit,
    color: u32,
}

impl Found {
    fn picture_for(&self, monitor: Option<&str>) -> Option<PathBuf> {
        let own = self
            .by_monitor
            .iter()
            .find(|(m, ..)| monitor.is_some_and(|n| n.eq_ignore_ascii_case(m)));
        if let Some((_, file, copy)) = own {
            if file.as_os_str().is_empty() {
                return None;
            }
            let there = [Some(file), copy.as_ref()].into_iter().flatten();
            if let Some(p) = there.into_iter().find(|p| p.is_file()) {
                return Some(p.clone());
            }
        }
        let all = self.all.as_ref()?;
        if all.is_file() {
            Some(all.clone())
        } else {
            windows_copy()
        }
    }
}

fn from_windows() -> windows::core::Result<Found> {
    unsafe {
        let dw: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)?;
        let mut by_monitor = Vec::new();
        for i in 0..dw.GetMonitorDevicePathCount()? {
            let Ok(monitor) = dw.GetMonitorDevicePathAt(i).map(take_string) else {
                continue;
            };
            if let Ok(file) = dw.GetWallpaper(&HSTRING::from(&monitor)) {
                by_monitor.push((monitor, take_string(file).into(), None));
            }
        }
        Ok(Found {
            by_monitor,
            all: crate::theme::wallpaper_path().map(Into::into),
            fit: Fit::from_windows(dw.GetPosition()?),
            color: dw.GetBackgroundColor().map_or(0, |c| c.0),
        })
    }
}

fn from_registry() -> Found {
    use windows::core::w;
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    const KEY: PCWSTR = w!(r"Control Panel\Desktop");
    let value =
        |name: PCWSTR| crate::util::reg_string(HKEY_CURRENT_USER, KEY, name).unwrap_or_default();
    let all = crate::theme::wallpaper_path().map(PathBuf::from);
    let themes = themes();
    // With a picture per monitor Explorer notes each in a value of its own and
    // copies it to a file with the same number.
    let by_monitor: Vec<_> = (0..16)
        .map_while(|n| {
            let name = HSTRING::from(format!("TranscodedImageCache_{n:03}"));
            crate::util::reg_binary(HKEY_CURRENT_USER, KEY, &name)
        })
        .enumerate()
        .filter_map(|(n, v)| {
            let (file, monitor) = cached(&v)?;
            let copy = themes
                .as_ref()
                .map(|t| t.join(format!("Transcoded_{n:03}")));
            Some((monitor, file.into(), copy))
        })
        .collect();
    Found {
        by_monitor: if still_current(&by_monitor, all.as_deref(), themes.as_deref()) {
            by_monitor
        } else {
            Vec::new()
        },
        all,
        fit: Fit::from_registry(&value(w!("WallpaperStyle")), &value(w!("TileWallpaper"))),
        color: unsafe { GetSysColor(COLOR_BACKGROUND) },
    }
}

/// The picture's file and the monitor in one of Explorer's TranscodedImageCache
/// values: 24 bytes about the picture, then two texts with room for 260 and
/// 128 characters.
fn cached(value: &[u8]) -> Option<(String, String)> {
    let text = |from: usize, chars: usize| {
        let units: Vec<u16> = value
            .get(from..from + chars * 2)?
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();
        (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
    };
    Some((text(24, 260)?, text(24 + 260 * 2, 128)?))
}

/// Whether Explorer's pictures per monitor are still what was chosen last. A
/// program can set one picture for all (or none) without Explorer, and then
/// Windows' current one is neither from that list nor one of Explorer's copies.
fn still_current(
    by_monitor: &[(String, PathBuf, Option<PathBuf>)],
    current: Option<&Path>,
    copies: Option<&Path>,
) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    current.is_some_and(|c| {
        by_monitor.iter().any(|(_, f, _)| lower(f) == lower(c))
            || c.parent()
                .zip(copies)
                .is_some_and(|(a, b)| lower(a) == lower(b))
    })
}

/// A rectangle in whole pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Which part of an `iw` x `ih` picture lands where on `monitor`: the part of
/// the picture, and its place counted from the monitor's corner. None when the
/// picture doesn't reach the monitor. (Tiling is done by `tile`.)
fn place(fit: Fit, iw: i32, ih: i32, area: RECT, monitor: RECT) -> Option<(Px, Px)> {
    if iw <= 0 || ih <= 0 {
        return None;
    }
    let (aw, ah) = (
        f64::from(area.right - area.left),
        f64::from(area.bottom - area.top),
    );
    let (fw, fh) = (f64::from(iw), f64::from(ih));
    let (sx, sy) = match fit {
        Fit::Fill | Fit::Span => {
            let s = (aw / fw).max(ah / fh);
            (s, s)
        }
        Fit::Whole => {
            let s = (aw / fw).min(ah / fh);
            (s, s)
        }
        Fit::Stretch => (aw / fw, ah / fh),
        Fit::Center | Fit::Tile => (1.0, 1.0),
    };
    // One axis: the picture centered in the area, cut to the monitor.
    let axis = |i: i32, s: f64, a0: i32, a1: i32, m0: i32, m1: i32| {
        let len = f64::from(i) * s;
        let start = (f64::from(a0 + a1) - len) / 2.0;
        let d0 = start.round().max(f64::from(m0));
        let d1 = (start + len).round().min(f64::from(m1));
        if d1 - d0 < 1.0 {
            return None;
        }
        let s0 = (((d0 - start) / s).round() as i32).clamp(0, i - 1);
        let s1 = (((d1 - start) / s).round() as i32).clamp(s0 + 1, i);
        Some((s0, s1 - s0, d0 as i32 - m0, (d1 - d0) as i32))
    };
    let (x, w, dx, dw) = axis(iw, sx, area.left, area.right, monitor.left, monitor.right)?;
    let (y, h, dy, dh) = axis(ih, sy, area.top, area.bottom, monitor.top, monitor.bottom)?;
    Some((
        Px { x, y, w, h },
        Px {
            x: dx,
            y: dy,
            w: dw,
            h: dh,
        },
    ))
}

/// Rows of a picture (4 bytes a pixel, premultiplied BGRA) over the plain
/// color `bg` (B, G, R).
fn lay_over(pixels: &mut [u8], bg: [u8; 3]) {
    for px in pixels.chunks_exact_mut(4) {
        let rest = 255 - u32::from(px[3]);
        if rest != 0 {
            for (c, b) in px.iter_mut().zip(bg) {
                *c = (u32::from(*c) + (u32::from(b) * rest + 127) / 255).min(255) as u8;
            }
        }
        px[3] = 255;
    }
}

/// Repeats the `w` x `h` tile in the top-left corner of `out` over all of it.
fn tile(out: &mut [u8], width: usize, height: usize, w: usize, h: usize) {
    for y in 0..height {
        let row = y * width * 4;
        if y >= h {
            let from = (y % h) * width * 4;
            out.copy_within(from..from + width * 4, row);
            continue;
        }
        for x in w..width {
            let from = row + (x % w) * 4;
            out.copy_within(from..from + 4, row + x * 4);
        }
    }
}

/// One monitor's finished picture, ready to copy to the screen.
pub struct Picture(HBITMAP);

impl Picture {
    pub fn handle(&self) -> HBITMAP {
        self.0
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

/// Draws the plan's picture at the monitor's size. None when it is only color.
pub fn render(plan: &Plan) -> windows::core::Result<Option<Picture>> {
    let Some((file, _)) = &plan.file else {
        return Ok(None);
    };
    let (w, h) = (
        plan.monitor.right - plan.monitor.left,
        plan.monitor.bottom - plan.monitor.top,
    );
    if w <= 0 || h <= 0 {
        return Ok(None);
    }
    let (wic, image) = open(file)?;
    let (mut iw, mut ih) = (0u32, 0u32);
    unsafe { image.GetSize(&mut iw, &mut ih) }?;
    let (iw, ih) = (
        i32::try_from(iw).unwrap_or(0),
        i32::try_from(ih).unwrap_or(0),
    );
    let (from, to) = if plan.fit == Fit::Tile {
        let part = Px {
            x: 0,
            y: 0,
            w: iw.min(w),
            h: ih.min(h),
        };
        (part, part)
    } else {
        match place(plan.fit, iw, ih, plan.area, plan.monitor) {
            Some(p) => p,
            None => return Ok(None),
        }
    };
    if to.w <= 0 || to.h <= 0 {
        return Ok(None);
    }

    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top row first
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let picture =
        Picture(unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }?);
    // The bitmap's own memory: w * h * 4 bytes for as long as `picture` lives.
    let out = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize) };
    let bg = bgr(plan.color);
    let stride = w as usize * 4;
    if to != (Px { x: 0, y: 0, w, h }) && plan.fit != Fit::Tile {
        for px in out.chunks_exact_mut(4) {
            px.copy_from_slice(&[bg[0], bg[1], bg[2], 255]);
        }
    }
    let first = to.y as usize * stride + to.x as usize * 4;
    unsafe {
        let source = scaled(&wic, &image, from, to)?;
        // The last row ends where the picture does, not at the full stride.
        let last = first + (to.h as usize - 1) * stride + to.w as usize * 4;
        source.CopyPixels(std::ptr::null(), stride as u32, &mut out[first..last])?;
    }
    for y in 0..to.h as usize {
        let row = first + y * stride;
        lay_over(&mut out[row..row + to.w as usize * 4], bg);
    }
    if plan.fit == Fit::Tile {
        tile(out, w as usize, h as usize, to.w as usize, to.h as usize);
    }
    Ok(Some(picture))
}

/// 0x00BBGGRR as B, G, R bytes.
fn bgr(color: u32) -> [u8; 3] {
    let c = COLORREF(color).0;
    [(c >> 16) as u8, (c >> 8) as u8, c as u8]
}

/// The part `from` of `image` at the size of `to`, as premultiplied BGRA.
unsafe fn scaled(
    wic: &IWICImagingFactory,
    image: &IWICBitmapSource,
    from: Px,
    to: Px,
) -> windows::core::Result<IWICBitmapSource> {
    let clip = wic.CreateBitmapClipper()?;
    clip.Initialize(
        image,
        &WICRect {
            X: from.x,
            Y: from.y,
            Width: from.w,
            Height: from.h,
        },
    )?;
    let conv = wic.CreateFormatConverter()?;
    conv.Initialize(
        &clip,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )?;
    if (from.w, from.h) == (to.w, to.h) {
        return conv.cast();
    }
    let scaler = wic.CreateBitmapScaler()?;
    scaler.Initialize(
        &conv,
        to.w as u32,
        to.h as u32,
        WICBitmapInterpolationModeFant,
    )?;
    scaler.cast()
}

/// Opens a picture file, turned the way its camera says it was held.
fn open(file: &Path) -> windows::core::Result<(IWICImagingFactory, IWICBitmapSource)> {
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_ALL)?;
        let frame = wic
            .CreateDecoderFromFilename(
                &HSTRING::from(file.as_os_str()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?
            .GetFrame(0)?;
        let turn = turn_of(orientation(&frame));
        if turn == WICBitmapTransformRotate0 {
            return Ok((wic, frame.cast()?));
        }
        let turned = wic.CreateBitmapFlipRotator()?;
        // Decoded whole first: turning reads the picture column by column.
        let whole = wic.CreateBitmapFromSource(&frame, WICBitmapCacheOnLoad)?;
        turned.Initialize(&whole, turn)?;
        Ok((wic, turned.cast()?))
    }
}

/// The EXIF orientation of a photo (1 when it has none).
unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    use windows::core::w;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    let Ok(meta) = frame.GetMetadataQueryReader() else {
        return 1;
    };
    for name in [w!("/app1/ifd/{ushort=274}"), w!("/ifd/{ushort=274}")] {
        let mut v = PROPVARIANT::default();
        if meta.GetMetadataByName(name, &mut v).is_ok() {
            if let Ok(o) = u16::try_from(&v) {
                return o;
            }
        }
    }
    1
}

/// What undoes EXIF orientation `o`. (WIC turns first, then flips.)
fn turn_of(o: u16) -> WICBitmapTransformOptions {
    let and = |a: WICBitmapTransformOptions, b: WICBitmapTransformOptions| {
        WICBitmapTransformOptions(a.0 | b.0)
    };
    match o {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        5 => and(WICBitmapTransformRotate90, WICBitmapTransformFlipHorizontal),
        6 => WICBitmapTransformRotate90,
        7 => and(
            WICBitmapTransformRotate270,
            WICBitmapTransformFlipHorizontal,
        ),
        8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }
    const fn px(x: i32, y: i32, w: i32, h: i32) -> Px {
        Px { x, y, w, h }
    }
    const WIDE: RECT = rect(0, 0, 3440, 1440);

    #[test]
    fn fill_cuts_the_sides_that_stick_out() {
        // 16:9 on 21:9: full width, cut at top and bottom.
        let (from, to) = place(Fit::Fill, 3840, 2160, WIDE, WIDE).unwrap();
        assert_eq!(to, px(0, 0, 3440, 1440));
        assert_eq!((from.x, from.w), (0, 3840));
        assert!((from.h - 1607).abs() <= 1 && (from.y - 276).abs() <= 1);
    }

    #[test]
    fn fit_leaves_borders_and_shows_everything() {
        let (from, to) = place(Fit::Whole, 1000, 1000, WIDE, WIDE).unwrap();
        assert_eq!(from, px(0, 0, 1000, 1000));
        assert_eq!(to, px(1000, 0, 1440, 1440));
    }

    #[test]
    fn center_keeps_the_size() {
        let (from, to) = place(Fit::Center, 1000, 2000, WIDE, WIDE).unwrap();
        assert_eq!(from, px(0, 280, 1000, 1440));
        assert_eq!(to, px(1220, 0, 1000, 1440));
    }

    #[test]
    fn stretch_uses_all_of_both() {
        let (from, to) = place(Fit::Stretch, 640, 480, WIDE, WIDE).unwrap();
        assert_eq!((from, to), (px(0, 0, 640, 480), px(0, 0, 3440, 1440)));
    }

    #[test]
    fn span_goes_on_from_one_monitor_to_the_next() {
        // One above the other, the upper one at negative coordinates.
        let (up, all) = (rect(0, -1440, 3440, 0), rect(0, -1440, 3440, 1440));
        let (a, ta) = place(Fit::Span, 3440, 2880, all, up).unwrap();
        let (b, tb) = place(Fit::Span, 3440, 2880, all, WIDE).unwrap();
        assert_eq!((a, ta), (px(0, 0, 3440, 1440), px(0, 0, 3440, 1440)));
        assert_eq!((b, tb), (px(0, 1440, 3440, 1440), px(0, 0, 3440, 1440)));
    }

    #[test]
    fn a_monitor_the_picture_does_not_reach_stays_plain() {
        let far = rect(3440, 5000, 5360, 6080);
        assert_eq!(place(Fit::Center, 100, 100, WIDE, far), None);
        assert_eq!(place(Fit::Fill, 0, 100, WIDE, WIDE), None);
    }

    #[test]
    fn a_very_thin_picture_keeps_at_least_a_pixel() {
        let (from, to) = place(Fit::Fill, 1, 4000, WIDE, WIDE).unwrap();
        assert!(from.w == 1 && from.h >= 1);
        assert_eq!(to, px(0, 0, 3440, 1440));
    }

    #[test]
    fn see_through_parts_show_the_color() {
        let mut p = [0, 0, 0, 0, 10, 20, 30, 255, 50, 50, 50, 128];
        lay_over(&mut p, [100, 0, 200]);
        assert_eq!(&p[0..4], &[100, 0, 200, 255]);
        assert_eq!(&p[4..8], &[10, 20, 30, 255]);
        assert_eq!(&p[8..12], &[100, 50, 150, 255]);
    }

    #[test]
    fn tiles_repeat_both_ways() {
        // A 2x1 tile over 5x2.
        let mut out = vec![0u8; 5 * 2 * 4];
        out[0..8].copy_from_slice(&[1, 1, 1, 1, 2, 2, 2, 2]);
        tile(&mut out, 5, 2, 2, 1);
        let firsts: Vec<u8> = out.iter().step_by(4).copied().collect();
        assert_eq!(firsts, [1, 2, 1, 2, 1, 1, 2, 1, 2, 1]);
    }

    fn cache_value(file: &str, monitor: &str) -> Vec<u8> {
        let mut v = vec![0u8; 800];
        for (at, text) in [(24, file), (544, monitor)] {
            for (n, c) in text.encode_utf16().enumerate() {
                v[at + n * 2..at + n * 2 + 2].copy_from_slice(&c.to_le_bytes());
            }
        }
        v
    }

    #[test]
    fn reads_explorers_picture_per_monitor() {
        let m = r"\\?\DISPLAY#GSM774B#5&1&0&UID4352#{e6f07b5f}";
        let v = cache_value(r"C:\p\é.jpg", m);
        assert_eq!(cached(&v), Some((r"C:\p\é.jpg".into(), m.into())));
        assert_eq!(cached(&v[..600]), None);
        assert_eq!(cached(&cache_value("", m)), None);
        assert_eq!(cached(&[]), None);
    }

    #[test]
    fn a_picture_set_later_for_all_monitors_wins() {
        let list = [("m".to_string(), PathBuf::from(r"C:\p\a.jpg"), None)];
        let copies = Some(Path::new(r"C:\Themes"));
        let current = |c: Option<&str>| still_current(&list, c.map(Path::new), copies);
        assert!(current(Some(r"c:\P\a.jpg")));
        assert!(current(Some(r"C:\Themes\TranscodedWallpaper")));
        assert!(!current(Some(r"C:\p\new.jpg")));
        assert!(!current(None));
    }

    #[test]
    fn registry_styles() {
        assert_eq!(Fit::from_registry("10", "0"), Fit::Fill);
        assert_eq!(Fit::from_registry("6", "0"), Fit::Whole);
        assert_eq!(Fit::from_registry("0", "1"), Fit::Tile);
        assert_eq!(Fit::from_registry("0", "0"), Fit::Center);
        assert_eq!(Fit::from_registry("22", "0"), Fit::Span);
        assert_eq!(Fit::from_registry("", ""), Fit::Fill);
    }

    /// A 2x1 24-bit BMP file: red, then blue.
    fn bmp() -> Vec<u8> {
        let mut b = Vec::from(*b"BM");
        for v in [62u32, 0, 54, 40, 2, 1] {
            b.extend(v.to_le_bytes());
        }
        b.extend([1, 0, 24, 0]);
        for v in [0u32, 8, 0, 0, 0, 0] {
            b.extend(v.to_le_bytes());
        }
        b.extend([0, 0, 255, 255, 0, 0, 0, 0]);
        b
    }

    #[test]
    fn renders_a_file_at_the_monitors_size() {
        use windows::Win32::Graphics::Gdi::{GetObjectW, DIBSECTION};
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let file = std::env::temp_dir().join(format!("beckon-wall-{}.bmp", std::process::id()));
        std::fs::write(&file, bmp()).unwrap();
        let mut plan = Plan {
            monitor: rect(100, 50, 104, 54),
            file: Some((file.clone(), None)),
            fit: Fit::Center,
            area: rect(100, 50, 104, 54),
            color: 0x0000_FF00, // green
        };
        let pixels = |plan: &Plan| {
            let p = render(plan).unwrap().unwrap();
            let mut d = DIBSECTION::default();
            unsafe {
                GetObjectW(
                    p.handle().into(),
                    std::mem::size_of::<DIBSECTION>() as i32,
                    Some(&mut d as *mut _ as *mut _),
                );
                std::slice::from_raw_parts(d.dsBm.bmBits as *const [u8; 4], 16).to_vec()
            }
        };
        let (green, red, blue) = ([0, 255, 0, 255], [0, 0, 255, 255], [255, 0, 0, 255]);
        let p = pixels(&plan);
        assert_eq!(p[0], green);
        // 1 high in 4: one of the two middle rows.
        let row = p.iter().position(|x| *x == red).unwrap();
        assert!(row == 5 || row == 9);
        assert_eq!(&p[row - 1..row + 3], &[green, red, blue, green]);
        plan.fit = Fit::Tile;
        let p = pixels(&plan);
        assert_eq!(&p[12..16], &[red, blue, red, blue]);
        plan.fit = Fit::Stretch;
        let p = pixels(&plan);
        assert_eq!((p[0], p[15]), (red, blue));
        let _ = std::fs::remove_file(file);
    }
}
