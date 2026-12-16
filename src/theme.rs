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

fn personalize_dword(name: windows::core::PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    ok.is_ok().then_some(value)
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
        // With blur behind, the fill can be more see-through. With Windows
        // transparency effects off, the bar is opaque like the rest of Windows.
        let bg_alpha = if !transparency_enabled() {
            1.0
        } else if blur {
            0.72
        } else {
            0.92
        };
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
