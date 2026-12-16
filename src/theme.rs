//! Colors, following the Windows light/dark setting unless overridden.

use windows::core::w;
use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

use crate::config::ThemeMode;
use crate::render::Rgba;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    pub bar_bg: Rgba,
    pub bar_border: Rgba,
    pub text: Rgba,
    pub text_dim: Rgba,
    pub hover: Rgba,
    pub pressed: Rgba,
    pub accent: Rgba,
}

fn system_uses_light() -> bool {
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    ok.is_ok() && value != 0
}

fn accent() -> Rgba {
    let mut argb = 0u32;
    let mut opaque = windows::core::BOOL(0);
    if unsafe { DwmGetColorizationColor(&mut argb, &mut opaque) }.is_ok() {
        return Rgba::hex(argb & 0x00FF_FFFF, 1.0);
    }
    Rgba::hex(0x4CC2FF, 1.0)
}

impl Theme {
    pub fn current(mode: ThemeMode, blur: bool) -> Theme {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => !system_uses_light(),
        };
        // With blur behind, the fill can be more see-through.
        let bg_alpha = if blur { 0.72 } else { 0.92 };
        if dark {
            Theme {
                dark,
                bar_bg: Rgba::hex(0x1C1C1C, bg_alpha),
                bar_border: Rgba::hex(0xFFFFFF, 0.08),
                text: Rgba::hex(0xFFFFFF, 0.95),
                text_dim: Rgba::hex(0xFFFFFF, 0.65),
                hover: Rgba::hex(0xFFFFFF, 0.08),
                pressed: Rgba::hex(0xFFFFFF, 0.05),
                accent: accent(),
            }
        } else {
            Theme {
                dark,
                bar_bg: Rgba::hex(0xF3F3F3, bg_alpha),
                bar_border: Rgba::hex(0x000000, 0.08),
                text: Rgba::hex(0x000000, 0.90),
                text_dim: Rgba::hex(0x000000, 0.60),
                hover: Rgba::hex(0x000000, 0.06),
                pressed: Rgba::hex(0x000000, 0.04),
                accent: accent(),
            }
        }
    }
}
