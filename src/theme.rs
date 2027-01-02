//! Colors, following the Windows light/dark setting unless overridden.

use windows::core::w;
use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
use windows::Win32::System::Registry::HKEY_CURRENT_USER;

use crate::config::ThemeMode;
use crate::render::Rgba;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub dark: bool,
    /// Dark with true black surfaces.
    pub black: bool,
    pub bar_bg: Rgba,
    pub bar_border: Rgba,
    pub text: Rgba,
    pub text_dim: Rgba,
    pub hover: Rgba,
    pub pressed: Rgba,
    pub accent: Rgba,
    /// Text and symbols on the accent colour.
    pub on_accent: Rgba,
}

fn personalize_dword(name: windows::core::PCWSTR) -> Option<u32> {
    crate::util::reg_dword(
        HKEY_CURRENT_USER,
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
        name,
    )
}

fn system_uses_light() -> bool {
    personalize_dword(w!("SystemUsesLightTheme")).unwrap_or(0) != 0
}

/// True when Windows is in dark mode.
pub fn system_is_dark() -> bool {
    !system_uses_light()
}

/// The Windows "Transparency effects" setting (on unless turned off).
pub fn transparency_enabled() -> bool {
    personalize_dword(w!("EnableTransparency")).unwrap_or(1) != 0
}

/// Beckon's own theme settings (`[theme]`), set when the config loads.
#[derive(Clone, Debug, Default)]
struct Options {
    /// The black theme: nothing shines through it.
    black: bool,
    accent: String,
    custom: String,
    translucency: String,
}

thread_local! {
    static OPTIONS: std::cell::RefCell<Options> = std::cell::RefCell::new(Options::default());
    /// Wallpaper accent, by wallpaper path and modified time.
    /// Wallpaper path, its mtime and the picked color (None: no usable color).
    static WALL: std::cell::RefCell<Option<(String, u64, Option<Rgba>)>> = const { std::cell::RefCell::new(None) };
}

pub fn set_options(c: &crate::config::ThemeCfg, mode: ThemeMode) {
    OPTIONS.with(|o| {
        *o.borrow_mut() = Options {
            black: mode == ThemeMode::Black,
            accent: c.accent.to_lowercase(),
            custom: c.custom_color.clone(),
            translucency: c.translucency.to_lowercase(),
        }
    });
}

/// Whether the black theme is on.
pub fn is_black() -> bool {
    OPTIONS.with(|o| o.borrow().black)
}

/// Whether bars get the blur behind them: Beckon's translucency setting, or
/// with "system" the bar's blur switch and Windows' transparency effects.
pub fn wants_blur(bar_blur: bool) -> bool {
    if is_black() {
        return false;
    }
    match OPTIONS.with(|o| o.borrow().translucency.clone()).as_str() {
        "off" => false,
        "light" | "strong" => true,
        _ => bar_blur && transparency_enabled(),
    }
}

/// Whether panels let the screen shine through (on Windows' acrylic).
pub fn see_through() -> bool {
    !is_black() && transparency_enabled() && OPTIONS.with(|o| o.borrow().translucency != "off")
}

/// How opaque the bar's fill is.
fn bg_alpha(blur: bool) -> f32 {
    match OPTIONS.with(|o| o.borrow().translucency.clone()).as_str() {
        "off" => 1.0,
        "light" => 0.86,
        "strong" => 0.62,
        _ if !transparency_enabled() => 1.0,
        _ if blur => 0.72,
        _ => 0.92,
    }
}

/// Parses "#RRGGBB" or "RRGGBB".
pub fn parse_color(s: &str) -> Option<Rgba> {
    let h = s.trim().trim_start_matches('#');
    (h.len() == 6)
        .then(|| u32::from_str_radix(h, 16).ok())
        .flatten()
        .map(|v| Rgba::hex(v, 1.0))
}

/// How bright a colour looks (WCAG's relative luminance, 0 to 1).
fn luminance(c: Rgba) -> f32 {
    let lin = |v: f32| match v <= 0.04045 {
        true => v / 12.92,
        false => ((v + 0.055) / 1.055).powf(2.4),
    };
    0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
}

/// How well two colours stand out from each other: 1 (not at all) to 21.
pub fn contrast(a: Rgba, b: Rgba) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `c` made just light (or in the light theme dark) enough to be read on
/// Beckon's panels. Windows' own accent colours are meant to have white text on
/// them and can be too dark for a dark panel. The hue stays.
fn readable(c: Rgba, dark: bool) -> Rgba {
    const ENOUGH: f32 = 4.5;
    // The lightest dark surface and the darkest light one.
    let under = Rgba::hex(if dark { 0x2C2C2C } else { 0xEBEBEB }, 1.0);
    let (h, s, v) = hsv(c.0, c.1, c.2);
    let shade = |i: u32| {
        let t = i as f32 / 50.0;
        // Brighter first, and only then paler: that keeps the colour lively.
        let (s, v) = match (dark, t <= 1.0) {
            (true, true) => (s, v + (1.0 - v) * t),
            (true, false) => (s * (2.0 - t), 1.0),
            (false, _) => (s, v * (1.0 - t / 2.0)),
        };
        let (r, g, b) = from_hsv(h, s, v);
        Rgba(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, c.3)
    };
    if contrast(c, under) >= ENOUGH {
        return c;
    }
    (1..=100)
        .map(shade)
        .find(|c| contrast(*c, under) >= ENOUGH)
        .unwrap_or(c)
}

fn accent() -> Rgba {
    let o = OPTIONS.with(|o| o.borrow().clone());
    match o.accent.as_str() {
        "custom" => {
            if let Some(c) = parse_color(&o.custom) {
                return c;
            }
        }
        "wallpaper" => {
            if let Some(c) = wallpaper_accent() {
                return c;
            }
        }
        _ => {}
    }
    windows_accent()
}

/// The current wallpaper's file.
pub fn wallpaper_path() -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut buf = [0u16; 520];
    unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr() as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .ok()?;
    }
    let p = crate::util::from_wide(&buf);
    (!p.is_empty()).then_some(p)
}

/// A lively color from the wallpaper (cached until the wallpaper changes).
fn wallpaper_accent() -> Option<Rgba> {
    let path = wallpaper_path()?;
    let mtime = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    if let Some(c) = WALL.with(|w| {
        w.borrow()
            .as_ref()
            .filter(|(p, t, _)| *p == path && *t == mtime)
            .map(|(_, _, c)| *c)
    }) {
        return c;
    }
    // Failures are cached too (a grey or unreadable picture), so menus don't
    // decode the wallpaper again every time they open.
    let c = sample_image(&path);
    WALL.with(|w| *w.borrow_mut() = Some((path, mtime, c)));
    c
}

/// Decodes an image small and picks its most colorful common hue, then makes
/// it bright enough to read on dark and light surfaces.
fn sample_image(path: &str) -> Option<Rgba> {
    use windows::core::HSTRING;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    const N: u32 = 48;
    let px = unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = wic
            .CreateDecoderFromFilename(
                &HSTRING::from(path),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, N, N, WICBitmapInterpolationModeFant)
            .ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let mut buf = vec![0u8; (N * N * 4) as usize];
        conv.CopyPixels(std::ptr::null(), N * 4, &mut buf).ok()?;
        buf
    };
    pick_accent(&px)
        .map(|(r, g, b)| Rgba::hex(((r as u32) << 16) | ((g as u32) << 8) | b as u32, 1.0))
}

/// RGB to (hue 0..360, saturation 0..1, value 0..1).
fn hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = if max == 0.0 { 0.0 } else { d / max };
    (h, s, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (
        ((r + m) * 255.0).round() as u8,
        ((g + m) * 255.0).round() as u8,
        ((b + m) * 255.0).round() as u8,
    )
}

/// From BGRA pixels: the hue bucket with the most saturation-weighted
/// pixels, as a clear, mid-bright color. None for a gray image.
fn pick_accent(bgra: &[u8]) -> Option<(u8, u8, u8)> {
    let mut buckets = [(0.0f32, 0.0f32, 0.0f32); 24]; // weight, sum sat, sum val
    let mut hue_x = [0.0f32; 24];
    let mut hue_y = [0.0f32; 24];
    for p in bgra.chunks_exact(4) {
        let (b, g, r) = (
            p[0] as f32 / 255.0,
            p[1] as f32 / 255.0,
            p[2] as f32 / 255.0,
        );
        let (h, s, v) = hsv(r, g, b);
        if s < 0.18 || v < 0.15 {
            continue;
        }
        let w = s * s * v;
        let i = ((h / 15.0) as usize).min(23);
        buckets[i].0 += w;
        buckets[i].1 += s * w;
        buckets[i].2 += v * w;
        hue_x[i] += h.to_radians().cos() * w;
        hue_y[i] += h.to_radians().sin() * w;
    }
    let (i, best) = buckets
        .iter()
        .enumerate()
        .max_by(|a, b| a.1 .0.total_cmp(&b.1 .0))?;
    if best.0 < 0.5 {
        return None;
    }
    let h = hue_y[i].atan2(hue_x[i]).to_degrees().rem_euclid(360.0);
    let s = (best.1 / best.0).clamp(0.45, 0.85);
    let v = (best.2 / best.0).clamp(0.75, 0.95);
    Some(from_hsv(h, s, v))
}

fn windows_accent() -> Rgba {
    let mut argb = 0u32;
    let mut opaque = windows::core::BOOL(0);
    if unsafe { DwmGetColorizationColor(&mut argb, &mut opaque) }.is_ok() {
        return Rgba::hex(argb & 0x00FF_FFFF, 1.0);
    }
    Rgba::hex(0x4CC2FF, 1.0)
}

impl Theme {
    /// What a panel or window is filled with: this colour and how solid it is
    /// in the dark and in the light theme. Black in the black one.
    pub fn surface(&self, dark: (u32, f32), light: (u32, f32)) -> Rgba {
        let (rgb, a) = match (self.black, self.dark) {
            (true, _) => (0x000000, 1.0),
            (_, true) => dark,
            _ => light,
        };
        Rgba::hex(rgb, a)
    }

    /// The same for what stands out from it, such as a card.
    pub fn raised(&self, dark: u32, light: u32) -> Rgba {
        let rgb = match (self.black, self.dark) {
            // Half as far from black as it is from the dark theme's panels.
            (true, _) => (dark & 0xFF).saturating_sub(0x1A) * 0x010101,
            (_, true) => dark,
            _ => light,
        };
        Rgba::hex(rgb, 1.0)
    }

    pub fn current(mode: ThemeMode, blur: bool) -> Theme {
        let dark = match mode {
            ThemeMode::Dark | ThemeMode::Black => true,
            ThemeMode::Light => false,
            ThemeMode::System => !system_uses_light(),
        };
        // With blur behind, the fill can be more see-through. With Windows
        // transparency effects off, the bar is opaque like the rest of Windows.
        let bg_alpha = bg_alpha(blur);
        let black = mode == ThemeMode::Black;
        if dark {
            Theme {
                dark,
                black,
                bar_bg: if black {
                    Rgba::hex(0x000000, 1.0)
                } else {
                    Rgba::hex(0x1C1C1C, bg_alpha)
                },
                // On black the outline is all that sets a panel apart.
                bar_border: Rgba::hex(0xFFFFFF, if black { 0.18 } else { 0.08 }),
                text: Rgba::hex(0xFFFFFF, 0.95),
                text_dim: Rgba::hex(0xFFFFFF, 0.65),
                hover: Rgba::hex(0xFFFFFF, 0.08),
                pressed: Rgba::hex(0xFFFFFF, 0.05),
                accent: readable(accent(), dark),
                on_accent: Rgba::hex(0x000000, 1.0),
            }
        } else {
            Theme {
                dark,
                black,
                bar_bg: Rgba::hex(0xF3F3F3, bg_alpha),
                bar_border: Rgba::hex(0x000000, 0.08),
                text: Rgba::hex(0x000000, 0.90),
                text_dim: Rgba::hex(0x000000, 0.60),
                hover: Rgba::hex(0x000000, 0.06),
                pressed: Rgba::hex(0x000000, 0.04),
                accent: readable(accent(), dark),
                on_accent: Rgba::hex(0xFFFFFF, 1.0),
            }
        }
    }
}

/// Makes Win32 popup menus (such as the task button menu) follow light/dark mode.
/// Uses uxtheme's SetPreferredAppMode (ordinal 135), which Explorer and most
/// shell tools use; nothing happens if it is missing.
pub fn apply_menu_mode() {
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else {
            return;
        };
        let set = GetProcAddress(ux, PCSTR(135 as *const u8));
        let flush = GetProcAddress(ux, PCSTR(136 as *const u8));
        if let Some(set) = set {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(set);
            // 2 = force dark, 3 = force light.
            set(if system_is_dark() { 2 } else { 3 });
        }
        if let Some(flush) = flush {
            let flush: extern "system" fn() = std::mem::transmute(flush);
            flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accent_from_pixels() {
        // Mostly blue with some gray: blue wins.
        let mut px = Vec::new();
        for _ in 0..300 {
            px.extend_from_slice(&[200, 80, 20, 255]); // BGRA blue-ish
        }
        for _ in 0..500 {
            px.extend_from_slice(&[128, 128, 128, 255]);
        }
        let (r, g, b) = pick_accent(&px).unwrap();
        assert!(b > r && b > g);
        assert!(pick_accent(&[128, 128, 128, 255].repeat(100)).is_none());
    }

    #[test]
    fn the_black_theme_is_black() {
        let t = Theme::current(ThemeMode::Black, true);
        let black = Rgba::hex(0x000000, 1.0);
        assert!(t.dark && t.bar_bg == black);
        assert_eq!(t.surface((0x202020, 0.8), (0xF7F7F7, 0.8)), black);
        // What stands out still does, a little.
        let (card, hover) = (t.raised(0x2C2C2C, 0), t.raised(0x363636, 0));
        assert!(card.0 > 0.0 && hover.0 > card.0 && hover.0 < 0.15);
    }

    #[test]
    fn accents_can_be_read() {
        // Windows' default blue, navy, purple, dark grey, yellow, black, white.
        for rgb in [
            0x0078D4, 0x000080, 0x744DA9, 0x4C4A48, 0xFFB900, 0x000000, 0xFFFFFF, 0xFF0000,
        ] {
            let c = Rgba::hex(rgb, 1.0);
            for (dark, unders, on) in [
                (true, [0x1C1C1C, 0x202020, 0x2B2B2B], 0x000000),
                (false, [0xF3F3F3, 0xF7F7F7, 0xFFFFFF], 0xFFFFFF),
            ] {
                let r = readable(c, dark);
                for u in unders.into_iter().chain([on]) {
                    let got = contrast(r, Rgba::hex(u, 1.0));
                    assert!(got >= 4.49, "{rgb:06X} dark={dark} on {u:06X}: {got}");
                }
            }
        }
        // One that is fine already stays as it is.
        let c = Rgba::hex(0x4CC2FF, 1.0);
        assert_eq!(readable(c, true), c);
        // Blue stays blue.
        let r = readable(Rgba::hex(0x0078D4, 1.0), true);
        assert!(r.2 > r.1 && r.1 > r.0);
    }
}
