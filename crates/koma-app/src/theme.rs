use gpui::{Rgba, rgb};
use koma_core::ThemeMode;

#[derive(Clone, Copy)]
pub struct ThemePalette {
    pub paper: Rgba,
    pub surface: Rgba,
    pub elevated: Rgba,
    pub hover: Rgba,
    pub rule: Rgba,
    pub rule_strong: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
    pub subtle: Rgba,
    pub shadow: Rgba,
}

impl From<ThemeMode> for ThemePalette {
    fn from(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                paper: rgb(0x00ff_ffff),
                surface: rgb(0x00f6_f6f7),
                elevated: rgb(0x00ff_ffff),
                hover: rgb(0x00f0_f0f2),
                rule: rgb(0x00e8_e8ec),
                rule_strong: rgb(0x00d4_d4dc),
                ink: rgb(0x0017_171a),
                muted: rgb(0x006f_6f78),
                subtle: rgb(0x009d_9da6),
                shadow: Rgba { a: 0.08, ..rgb(0) },
            },
            ThemeMode::Dark => Self {
                paper: rgb(0x000c_0c0e),
                surface: rgb(0x0016_161a),
                elevated: rgb(0x001c_1c21),
                hover: rgb(0x001f_1f25),
                rule: rgb(0x0020_2026),
                rule_strong: rgb(0x002d_2d35),
                ink: rgb(0x00f2_f2f5),
                muted: rgb(0x0096_96a0),
                subtle: rgb(0x0062_626c),
                shadow: Rgba { a: 0.45, ..rgb(0) },
            },
        }
    }
}
