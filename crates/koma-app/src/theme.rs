use gpui::{Rgba, rgb};
use koma_core::ThemeMode;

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
    pub shadow: Rgba,
}

impl From<ThemeMode> for ThemePalette {
    fn from(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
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
                shadow: Rgba { a: 0.08, ..rgb(0) },
            },
            ThemeMode::Dark => Self {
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
                shadow: Rgba { a: 0.45, ..rgb(0) },
            },
        }
    }
}
