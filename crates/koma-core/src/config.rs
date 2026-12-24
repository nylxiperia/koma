use serde::{Deserialize, Serialize};

/// Pure monochrome theme mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Light,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Light => "纯白",
            Self::Dark => "纯黑",
        }
    }
}

/// Primary scroll/page axis in the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingAxis {
    Horizontal,
    Vertical,
}

/// The 2x2 orthogonal reading modes supported by Koma.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingMode {
    #[default]
    HorizontalPaged,
    HorizontalContinuous,
    VerticalPaged,
    VerticalContinuous,
}

impl ReadingMode {
    pub const ALL: [Self; 4] = [
        Self::HorizontalPaged,
        Self::HorizontalContinuous,
        Self::VerticalPaged,
        Self::VerticalContinuous,
    ];

    pub const fn axis(self) -> ReadingAxis {
        match self {
            Self::HorizontalPaged | Self::HorizontalContinuous => ReadingAxis::Horizontal,
            Self::VerticalPaged | Self::VerticalContinuous => ReadingAxis::Vertical,
        }
    }

    pub const fn is_continuous(self) -> bool {
        matches!(self, Self::HorizontalContinuous | Self::VerticalContinuous)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HorizontalPaged => "horizontal_paged",
            Self::HorizontalContinuous => "horizontal_continuous",
            Self::VerticalPaged => "vertical_paged",
            Self::VerticalContinuous => "vertical_continuous",
        }
    }

    pub fn decode(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == value)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::HorizontalPaged | Self::VerticalPaged => "分页",
            Self::HorizontalContinuous => "横向连续",
            Self::VerticalContinuous => "纵向连续",
        }
    }

    #[must_use]
    pub const fn with_axis(self, axis: ReadingAxis) -> Self {
        match (axis, self.is_continuous()) {
            (ReadingAxis::Horizontal, false) => Self::HorizontalPaged,
            (ReadingAxis::Horizontal, true) => Self::HorizontalContinuous,
            (ReadingAxis::Vertical, false) => Self::VerticalPaged,
            (ReadingAxis::Vertical, true) => Self::VerticalContinuous,
        }
    }

    #[must_use]
    pub const fn with_continuous(self, continuous: bool) -> Self {
        match (self.axis(), continuous) {
            (ReadingAxis::Horizontal, false) => Self::HorizontalPaged,
            (ReadingAxis::Horizontal, true) => Self::HorizontalContinuous,
            (ReadingAxis::Vertical, false) => Self::VerticalPaged,
            (ReadingAxis::Vertical, true) => Self::VerticalContinuous,
        }
    }
}

/// User-customizable UI typography settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FontConfig {
    /// Custom UI font family name. `None` falls back to system default.
    pub ui_family: Option<String>,
    /// Base UI font size in logical pixels (clamped to 12.0..=22.0).
    pub base_size_px: f32,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            ui_family: None,
            base_size_px: 14.0,
        }
    }
}

impl FontConfig {
    pub const MIN_SIZE_PX: f32 = 12.0;
    pub const MAX_SIZE_PX: f32 = 22.0;

    /// Returns a normalized copy with trimmed family name and clamped size.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.ui_family = self
            .ui_family
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if !self.base_size_px.is_finite() {
            self.base_size_px = Self::default().base_size_px;
        }
        self.base_size_px = self
            .base_size_px
            .clamp(Self::MIN_SIZE_PX, Self::MAX_SIZE_PX);
        self
    }
}

/// Persistent application settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub theme: ThemeMode,
    pub font: FontConfig,
    pub default_reading_mode: ReadingMode,
    pub sidebar_collapsed: bool,
    /// User-resizable expanded sidebar width in logical pixels (clamped to 136..=320).
    pub sidebar_width_px: f32,
    /// Local folders watched/scanned for comics.
    pub library_roots: Vec<String>,
    /// Memory budget for decoded page bitmaps in MiB (clamped to 64..=4096).
    pub decode_cache_mib: u32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Light,
            font: FontConfig::default(),
            default_reading_mode: ReadingMode::HorizontalPaged,
            sidebar_collapsed: false,
            sidebar_width_px: Self::DEFAULT_SIDEBAR_WIDTH_PX,
            library_roots: Vec::new(),
            decode_cache_mib: 512,
        }
    }
}

impl AppConfig {
    pub const MIN_CACHE_MIB: u32 = 64;
    pub const MAX_CACHE_MIB: u32 = 4096;
    pub const DEFAULT_SIDEBAR_WIDTH_PX: f32 = 168.0;
    pub const MIN_SIDEBAR_WIDTH_PX: f32 = 136.0;
    pub const MAX_SIDEBAR_WIDTH_PX: f32 = 320.0;

    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.font = self.font.sanitized();
        if !self.sidebar_width_px.is_finite() {
            self.sidebar_width_px = Self::DEFAULT_SIDEBAR_WIDTH_PX;
        }
        self.sidebar_width_px = self
            .sidebar_width_px
            .clamp(Self::MIN_SIDEBAR_WIDTH_PX, Self::MAX_SIDEBAR_WIDTH_PX);
        self.decode_cache_mib = self
            .decode_cache_mib
            .clamp(Self::MIN_CACHE_MIB, Self::MAX_CACHE_MIB);
        self.library_roots = self
            .library_roots
            .into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_mode_codes_and_labels() {
        for (mode, label) in
            ReadingMode::ALL
                .into_iter()
                .zip(["分页", "横向连续", "分页", "纵向连续"])
        {
            assert_eq!(ReadingMode::decode(mode.as_str()), Some(mode));
            assert_eq!(mode.label(), label);
        }
        assert_eq!(ReadingMode::decode("paged"), None);
    }

    #[test]
    fn reading_mode_orthogonal_transforms() {
        let mode = ReadingMode::HorizontalPaged;
        assert_eq!(mode.axis(), ReadingAxis::Horizontal);
        assert!(!mode.is_continuous());

        let v_paged = mode.with_axis(ReadingAxis::Vertical);
        assert_eq!(v_paged, ReadingMode::VerticalPaged);

        let v_cont = v_paged.with_continuous(true);
        assert_eq!(v_cont, ReadingMode::VerticalContinuous);

        let h_cont = v_cont.with_axis(ReadingAxis::Horizontal);
        assert_eq!(h_cont, ReadingMode::HorizontalContinuous);
    }

    #[test]
    fn config_sanitization_clamps_bounds() {
        let cfg = AppConfig {
            theme: ThemeMode::Dark,
            font: FontConfig {
                ui_family: Some("   ".to_owned()),
                base_size_px: 99.0,
            },
            default_reading_mode: ReadingMode::VerticalContinuous,
            sidebar_collapsed: true,
            sidebar_width_px: 999.0,
            library_roots: vec!["  ".to_owned(), " D:\\Comics ".to_owned()],
            decode_cache_mib: 8,
        }
        .sanitized();

        assert_eq!(cfg.font.ui_family, None);
        assert!((cfg.font.base_size_px - FontConfig::MAX_SIZE_PX).abs() < f32::EPSILON);
        assert!((cfg.sidebar_width_px - AppConfig::MAX_SIDEBAR_WIDTH_PX).abs() < f32::EPSILON);
        assert_eq!(cfg.decode_cache_mib, AppConfig::MIN_CACHE_MIB);
        assert_eq!(cfg.library_roots, vec!["D:\\Comics".to_owned()]);
    }
}
