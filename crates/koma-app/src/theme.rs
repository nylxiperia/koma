use gpui::{Rgba, rgb};
use koma_core::{ThemeMode, ThemeStyle};

pub const TEXT_HEADING: f32 = 1.18;
pub const TEXT_BODY: f32 = 0.92;
pub const TEXT_CONTROL: f32 = 0.84;

#[derive(Clone, Copy)]
pub struct ThemePalette {
    pub paper: Rgba,
    pub surface: Rgba,
    pub elevated: Rgba,
    pub popover_bg: Rgba,
    pub popover_border: Rgba,
    pub hover: Rgba,
    pub rule: Rgba,
    pub rule_strong: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub on_accent: Rgba,
    pub shadow: Rgba,
}

impl ThemePalette {
    pub fn resolve(style: ThemeStyle, mode: ThemeMode) -> Self {
        match (style, mode) {
            (ThemeStyle::Monochrome, ThemeMode::Light) => Self {
                paper: rgb(0x00ff_ffff),
                surface: rgb(0x00f6_f6f7),
                elevated: rgb(0x00ff_ffff),
                popover_bg: Rgba {
                    a: 0.90,
                    ..rgb(0x00ff_ffff)
                },
                popover_border: Rgba {
                    a: 0.14,
                    ..rgb(0x0017_171a)
                },
                hover: rgb(0x00f0_f0f2),
                rule: rgb(0x00e8_e8ec),
                rule_strong: rgb(0x00d4_d4dc),
                ink: rgb(0x0017_171a),
                muted: rgb(0x006f_6f78),
                accent: rgb(0x0017_171a),
                accent_hover: rgb(0x006f_6f78),
                on_accent: rgb(0x00ff_ffff),
                shadow: Rgba { a: 0.08, ..rgb(0) },
            },
            (ThemeStyle::Monochrome, ThemeMode::Dark) => Self {
                paper: rgb(0x000c_0c0e),
                surface: rgb(0x0016_161a),
                elevated: rgb(0x001c_1c21),
                popover_bg: Rgba {
                    a: 0.90,
                    ..rgb(0x001c_1c21)
                },
                popover_border: Rgba {
                    a: 0.18,
                    ..rgb(0x00f2_f2f5)
                },
                hover: rgb(0x001f_1f25),
                rule: rgb(0x0020_2026),
                rule_strong: rgb(0x002d_2d35),
                ink: rgb(0x00f2_f2f5),
                muted: rgb(0x0096_96a0),
                accent: rgb(0x00f2_f2f5),
                accent_hover: rgb(0x0096_96a0),
                on_accent: rgb(0x000c_0c0e),
                shadow: Rgba { a: 0.45, ..rgb(0) },
            },
            (ThemeStyle::Flexoki, ThemeMode::Light) => Self {
                paper: rgb(0x00ff_fcf0),
                surface: rgb(0x00f2_f0e5),
                elevated: rgb(0x00ff_fcf0),
                popover_bg: Rgba {
                    a: 0.92,
                    ..rgb(0x00ff_fcf0)
                },
                popover_border: Rgba {
                    a: 0.28,
                    ..rgb(0x0087_8580)
                },
                hover: rgb(0x00e6_e4d9),
                rule: rgb(0x00ce_cdc3),
                rule_strong: rgb(0x0087_8580),
                ink: rgb(0x0010_0f0f),
                muted: rgb(0x0057_5653),
                accent: rgb(0x009d_4310),
                accent_hover: rgb(0x00bc_5215),
                on_accent: rgb(0x00ff_fcf0),
                shadow: Rgba {
                    a: 0.10,
                    ..rgb(0x0010_0f0f)
                },
            },
            (ThemeStyle::Flexoki, ThemeMode::Dark) => Self {
                paper: rgb(0x0010_0f0f),
                surface: rgb(0x001c_1b1a),
                elevated: rgb(0x0028_2726),
                popover_bg: Rgba {
                    a: 0.92,
                    ..rgb(0x001c_1b1a)
                },
                popover_border: Rgba {
                    a: 0.36,
                    ..rgb(0x006f_6e69)
                },
                hover: rgb(0x0028_2726),
                rule: rgb(0x0040_3e3c),
                rule_strong: rgb(0x006f_6e69),
                ink: rgb(0x00ce_cdc3),
                muted: rgb(0x0087_8580),
                accent: rgb(0x00ec_8b49),
                accent_hover: rgb(0x00da_702c),
                on_accent: rgb(0x0010_0f0f),
                shadow: Rgba { a: 0.45, ..rgb(0) },
            },
        }
    }
}

impl From<ThemeMode> for ThemePalette {
    fn from(mode: ThemeMode) -> Self {
        Self::resolve(ThemeStyle::Monochrome, mode)
    }
}
