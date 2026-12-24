use gpui::{Rgba, rgb};
use koma_core::ThemeMode;

#[derive(Clone, Copy)]
pub struct ThemePalette {
    pub canvas: Rgba,
    pub sidebar: Rgba,
    pub border: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
    pub active: Rgba,
}

impl From<ThemeMode> for ThemePalette {
    fn from(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                canvas: rgb(0x00ff_ffff),
                sidebar: rgb(0x00f7_f7f8),
                border: rgb(0x00e6_e6e8),
                ink: rgb(0x0014_1416),
                muted: rgb(0x006e_6e73),
                active: rgb(0x00ec_ecef),
            },
            ThemeMode::Dark => Self {
                canvas: rgb(0x000b_0b0c),
                sidebar: rgb(0x0013_1315),
                border: rgb(0x0024_2428),
                ink: rgb(0x00f5_f5f7),
                muted: rgb(0x0098_989f),
                active: rgb(0x0022_2226),
            },
        }
    }
}
