use gpui::{Rgba, rgb};
use koma_core::ThemeMode;

#[derive(Clone, Copy)]
pub struct ThemePalette {
    pub chrome: Rgba,
    pub canvas: Rgba,
    pub canvas_edge: Rgba,
    pub surface_subtle: Rgba,
    pub surface_elevated: Rgba,
    pub hover: Rgba,
    pub border: Rgba,
    pub ink: Rgba,
    pub muted: Rgba,
    pub subtle: Rgba,
}

impl From<ThemeMode> for ThemePalette {
    fn from(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                chrome: rgb(0x00f3_f3f5),
                canvas: rgb(0x00ff_ffff),
                canvas_edge: rgb(0x00e9_e9ec),
                surface_subtle: rgb(0x00f2_f2f5),
                surface_elevated: rgb(0x00ff_ffff),
                hover: rgb(0x00e8_e8ec),
                border: rgb(0x00e5_e5e9),
                ink: rgb(0x0018_181b),
                muted: rgb(0x0071_717a),
                subtle: rgb(0x009a_9aa2),
            },
            ThemeMode::Dark => Self {
                chrome: rgb(0x000a_0a0c),
                canvas: rgb(0x0013_1316),
                canvas_edge: rgb(0x001f_1f24),
                surface_subtle: rgb(0x001c_1c20),
                surface_elevated: rgb(0x0027_272c),
                hover: rgb(0x001f_1f24),
                border: rgb(0x0023_2329),
                ink: rgb(0x00f4_f4f6),
                muted: rgb(0x009c_9ca6),
                subtle: rgb(0x0068_6872),
            },
        }
    }
}
