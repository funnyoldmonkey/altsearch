//! Windows 11 Light/Dark theme detection, accent color sync, and Fluent palettes.

use std::ffi::c_void;
use windows::core::w;
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

#[derive(Debug, Clone, Copy)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb8(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a,
        }
    }

    pub const fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    pub fn to_d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub backdrop_overlay: Rgba,
    pub solid_fallback_bg: Rgba,
    pub surface_card: Rgba,
    pub surface_card_border: Rgba,
    pub surface_pill: Rgba,
    pub surface_pill_hover: Rgba,
    pub row_hover: Rgba,
    pub row_selected: Rgba,
    pub row_selected_border: Rgba,
    pub text_primary: Rgba,
    pub text_secondary: Rgba,
    /// Small italicized faded path color below each item.
    pub text_path_faded: Rgba,
    pub text_section_header: Rgba,
    pub divider: Rgba,
    pub accent: Rgba,
    pub accent_soft: Rgba,
    pub accent_text: Rgba,
    pub close_hover: Rgba,
    pub scrollbar_thumb: Rgba,
    pub scrollbar_thumb_hover: Rgba,
    pub badge_bg: Rgba,
    pub footer_bg: Rgba,
    pub frame_border: Rgba,
}

impl ThemePalette {
    pub fn from_system(force_dark: Option<bool>) -> Self {
        let is_dark = force_dark.unwrap_or_else(|| !read_apps_use_light_theme());
        let sys_accent = read_dwm_accent_color();
        if is_dark {
            Self::dark(sys_accent)
        } else {
            Self::light(sys_accent)
        }
    }

    pub fn dark(sys_accent: Option<(u8, u8, u8)>) -> Self {
        let accent = match sys_accent {
            Some((r, g, b)) => {
                // Ensure sufficient luminance in dark mode without turning neon
                let lr = (r as f32 / 255.0).max(0.38).min(0.86);
                let lg = (g as f32 / 255.0).max(0.55).min(0.92);
                let lb = (b as f32 / 255.0).max(0.72).min(0.98);
                Rgba::new(lr, lg, lb, 1.0)
            }
            None => Rgba::rgb8(118, 185, 237, 1.0),
        };

        Self {
            is_dark: true,
            backdrop_overlay: Rgba::rgb8(28, 28, 31, 0.76),
            solid_fallback_bg: Rgba::rgb8(28, 30, 35, 1.0),
            surface_card: Rgba::rgb8(255, 255, 255, 0.055),
            surface_card_border: Rgba::rgb8(255, 255, 255, 0.11),
            surface_pill: Rgba::rgb8(255, 255, 255, 0.055),
            surface_pill_hover: Rgba::rgb8(255, 255, 255, 0.105),
            row_hover: Rgba::rgb8(255, 255, 255, 0.055),
            row_selected: Rgba::rgb8(255, 255, 255, 0.095),
            row_selected_border: Rgba::rgb8(255, 255, 255, 0.13),
            text_primary: Rgba::rgb8(244, 246, 250, 0.96),
            text_secondary: Rgba::rgb8(212, 218, 228, 0.68),
            text_path_faded: Rgba::rgb8(205, 214, 226, 0.44),
            text_section_header: Rgba::rgb8(198, 208, 222, 0.54),
            divider: Rgba::rgb8(255, 255, 255, 0.08),
            accent,
            accent_soft: accent.with_alpha(0.18),
            accent_text: accent,
            close_hover: Rgba::rgb8(196, 43, 28, 0.90),
            scrollbar_thumb: Rgba::rgb8(255, 255, 255, 0.22),
            scrollbar_thumb_hover: Rgba::rgb8(255, 255, 255, 0.38),
            badge_bg: Rgba::rgb8(255, 255, 255, 0.075),
            footer_bg: Rgba::rgb8(16, 17, 20, 0.34),
            frame_border: Rgba::rgb8(255, 255, 255, 0.12),
        }
    }

    pub fn light(sys_accent: Option<(u8, u8, u8)>) -> Self {
        let accent = match sys_accent {
            Some((r, g, b)) => {
                let lr = (r as f32 / 255.0).min(0.45);
                let lg = (g as f32 / 255.0).min(0.55);
                let lb = (b as f32 / 255.0).max(0.42).min(0.84);
                Rgba::new(lr, lg, lb, 1.0)
            }
            None => Rgba::rgb8(0, 103, 192, 1.0),
        };

        Self {
            is_dark: false,
            backdrop_overlay: Rgba::rgb8(244, 245, 248, 0.80),
            solid_fallback_bg: Rgba::rgb8(243, 245, 248, 1.0),
            surface_card: Rgba::rgb8(255, 255, 255, 0.78),
            surface_card_border: Rgba::rgb8(0, 0, 0, 0.09),
            surface_pill: Rgba::rgb8(0, 0, 0, 0.045),
            surface_pill_hover: Rgba::rgb8(0, 0, 0, 0.085),
            row_hover: Rgba::rgb8(0, 0, 0, 0.04),
            row_selected: Rgba::rgb8(0, 0, 0, 0.07),
            row_selected_border: Rgba::rgb8(0, 0, 0, 0.10),
            text_primary: Rgba::rgb8(22, 26, 33, 0.94),
            text_secondary: Rgba::rgb8(50, 58, 70, 0.70),
            text_path_faded: Rgba::rgb8(42, 50, 62, 0.48),
            text_section_header: Rgba::rgb8(45, 53, 66, 0.56),
            divider: Rgba::rgb8(0, 0, 0, 0.075),
            accent,
            accent_soft: accent.with_alpha(0.14),
            accent_text: accent,
            close_hover: Rgba::rgb8(196, 43, 28, 0.92),
            scrollbar_thumb: Rgba::rgb8(0, 0, 0, 0.22),
            scrollbar_thumb_hover: Rgba::rgb8(0, 0, 0, 0.38),
            badge_bg: Rgba::rgb8(0, 0, 0, 0.055),
            footer_bg: Rgba::rgb8(0, 0, 0, 0.035),
            frame_border: Rgba::rgb8(0, 0, 0, 0.10),
        }
    }
}

fn read_apps_use_light_theme() -> bool {
    let mut val: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut _ as *mut c_void),
            Some(&mut size),
        )
    };
    status.is_ok() && val != 0
}

fn read_dwm_accent_color() -> Option<(u8, u8, u8)> {
    let mut val: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\DWM"),
            w!("AccentColor"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut _ as *mut c_void),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    // Registry AccentColor is ABGR
    let r = (val & 0xFF) as u8;
    let g = ((val >> 8) & 0xFF) as u8;
    let b = ((val >> 16) & 0xFF) as u8;
    Some((r, g, b))
}
