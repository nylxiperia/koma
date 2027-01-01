use serde::{Deserialize, Serialize};

/// Light/dark appearance mode shared across theme styles.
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
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub const fn label_for(self, style: ThemeStyle) -> &'static str {
        match (style, self) {
            (ThemeStyle::Monochrome, Self::Light) => "纯白",
            (ThemeStyle::Monochrome, Self::Dark) => "纯黑",
            (ThemeStyle::Flexoki, Self::Light) => "浅色",
            (ThemeStyle::Flexoki, Self::Dark) => "深色",
        }
    }
}

/// Visual palette style sharing the light/dark mode toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeStyle {
    #[default]
    Monochrome,
    Flexoki,
}

impl ThemeStyle {
    pub const ALL: [Self; 2] = [Self::Monochrome, Self::Flexoki];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Monochrome => "默认",
            Self::Flexoki => "Flexoki",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingDirection {
    #[default]
    Ltr,
    Rtl,
}

impl ReadingDirection {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Ltr => Self::Rtl,
            Self::Rtl => Self::Ltr,
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ltr => "ltr",
            Self::Rtl => "rtl",
        }
    }
    pub fn decode(value: &str) -> Option<Self> {
        match value {
            "ltr" => Some(Self::Ltr),
            "rtl" => Some(Self::Rtl),
            _ => None,
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ltr => "从左到右",
            Self::Rtl => "从右到左",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSource {
    pub id: String,
    pub name: String,
    pub url: String,
}

/// Only top-level navigation is restored across application launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarTab {
    #[default]
    Library,
    Favorites,
    History,
    Explore,
    Downloads,
    Settings,
}

/// Normal client size in logical pixels, independent of screen position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// Persistent application settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub theme: ThemeMode,
    pub theme_style: ThemeStyle,
    pub font: FontConfig,
    pub default_reading_mode: ReadingMode,
    #[serde(default)]
    pub default_reading_direction: ReadingDirection,
    #[serde(default)]
    pub active_source: Option<String>,
    pub last_tab: SidebarTab,
    pub window: Option<WindowState>,
    pub sidebar_collapsed: bool,
    /// User-resizable expanded sidebar width in logical pixels (clamped to 136..=320).
    pub sidebar_width_px: f32,
    /// Local folders watched/scanned for comics.
    pub library_roots: Vec<String>,
    /// Memory budget for decoded page bitmaps in MiB (clamped to 64..=4096).
    pub decode_cache_mib: u32,
    /// Encoded remote images on disk, in MiB.
    pub disk_cache_mib: u32,
    pub custom_catalogs: Vec<CatalogSource>,
    /// None selects the official index. "local" selects imported scripts.
    pub active_catalog: Option<String>,
    #[serde(skip_serializing)]
    pub source_catalog_url: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Light,
            theme_style: ThemeStyle::Monochrome,
            font: FontConfig::default(),
            default_reading_mode: ReadingMode::HorizontalPaged,
            last_tab: SidebarTab::default(),
            window: None,
            default_reading_direction: ReadingDirection::default(),
            active_source: None,
            sidebar_collapsed: false,
            sidebar_width_px: Self::DEFAULT_SIDEBAR_WIDTH_PX,
            library_roots: Vec::new(),
            decode_cache_mib: 512,
            disk_cache_mib: 1024,
            custom_catalogs: Vec::new(),
            active_catalog: None,
            source_catalog_url: None,
        }
    }
}

impl AppConfig {
    pub const MIN_CACHE_MIB: u32 = 64;
    pub const MAX_CACHE_MIB: u32 = 4096;
    pub const MIN_DISK_CACHE_MIB: u32 = 128;
    pub const MAX_DISK_CACHE_MIB: u32 = 8192;
    pub const DEFAULT_SIDEBAR_WIDTH_PX: f32 = 168.0;
    pub const MIN_SIDEBAR_WIDTH_PX: f32 = 136.0;
    pub const MAX_SIDEBAR_WIDTH_PX: f32 = 320.0;

    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.font = self.font.sanitized();
        self.window = self.window.filter(|w| {
            w.width.is_finite() && w.height.is_finite() && w.width > 0. && w.height > 0.
        });
        self.active_source = self
            .active_source
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "local");
        if !self.sidebar_width_px.is_finite() {
            self.sidebar_width_px = Self::DEFAULT_SIDEBAR_WIDTH_PX;
        }
        self.sidebar_width_px = self
            .sidebar_width_px
            .clamp(Self::MIN_SIDEBAR_WIDTH_PX, Self::MAX_SIDEBAR_WIDTH_PX);
        self.decode_cache_mib = self
            .decode_cache_mib
            .clamp(Self::MIN_CACHE_MIB, Self::MAX_CACHE_MIB);
        self.disk_cache_mib = self
            .disk_cache_mib
            .clamp(Self::MIN_DISK_CACHE_MIB, Self::MAX_DISK_CACHE_MIB);
        let legacy = self.source_catalog_url.take();
        if self.custom_catalogs.is_empty()
            && let Some(url) = legacy.as_deref().and_then(Self::catalog_url)
        {
            self.custom_catalogs.push(CatalogSource {
                id: "legacy".into(),
                name: "自定义仓库".into(),
                url,
            });
            self.active_catalog = Some("legacy".into());
        }
        let mut ids = std::collections::HashSet::new();
        let mut urls = std::collections::HashSet::new();
        self.custom_catalogs.retain_mut(|entry| {
            let Some(url) = Self::catalog_url(&entry.url) else {
                return false;
            };
            entry.url = url;
            entry.id = entry.id.trim().to_owned();
            entry.name = entry.name.trim().to_owned();
            !entry.name.is_empty()
                && !entry.id.is_empty()
                && entry.id != "local"
                && !ids.contains(&entry.id)
                && urls.insert(entry.url.clone())
                && ids.insert(entry.id.clone())
        });
        self.active_catalog = self
            .active_catalog
            .map(|id| id.trim().to_owned())
            .filter(|id| id == "local" || ids.contains(id));
        self.library_roots = self
            .library_roots
            .into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        self
    }

    pub fn catalog_url(input: &str) -> Option<String> {
        let input = input.trim();
        let (scheme, rest) = input.split_once("://")?;
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || rest.starts_with('/')
            || rest.split(['/', '?', '#']).next()?.contains('@')
            || input.contains('\\')
            || input.contains(char::is_whitespace)
        {
            return None;
        }
        let mut url = url::Url::parse(input).ok()?;
        url.host_str()?;
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        url.set_fragment(None);
        Some(url.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_style_preserves_serialized_name() -> serde_json::Result<()> {
        assert_eq!(ThemeStyle::Monochrome.label(), "默认");
        assert_eq!(serde_json::to_value(ThemeStyle::Monochrome)?, "monochrome");
        Ok(())
    }

    #[test]
    fn source_and_direction_config() -> serde_json::Result<()> {
        let mut config: AppConfig = serde_json::from_str("{}")?;
        assert_eq!(config.default_reading_direction, ReadingDirection::Ltr);
        for (key, expected) in [(" local ", None), (" ", None), (" demo ", Some("demo"))] {
            config.active_source = Some(key.into());
            config.default_reading_direction = config.default_reading_direction.toggled();
            let saved = serde_json::to_value(&config)?;
            let dir = config.default_reading_direction;
            assert_eq!(saved["default_reading_direction"], dir.as_str());
            assert_eq!(ReadingDirection::decode(dir.as_str()), Some(dir));
            assert_eq!(
                serde_json::from_value::<AppConfig>(saved)?
                    .sanitized()
                    .active_source
                    .as_deref(),
                expected
            );
        }
        Ok(())
    }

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
            theme_style: ThemeStyle::Flexoki,
            font: FontConfig {
                ui_family: Some("   ".to_owned()),
                base_size_px: 99.0,
            },
            default_reading_mode: ReadingMode::VerticalContinuous,
            sidebar_collapsed: true,
            sidebar_width_px: 999.0,
            library_roots: vec!["  ".to_owned(), " D:\\Comics ".to_owned()],
            decode_cache_mib: 8,
            disk_cache_mib: 10,
            source_catalog_url: Some("  https://example.org/index.json  ".into()),
            ..AppConfig::default()
        }
        .sanitized();

        assert_eq!(cfg.theme_style, ThemeStyle::Flexoki);
        assert_eq!(cfg.font.ui_family, None);
        assert!((cfg.font.base_size_px - FontConfig::MAX_SIZE_PX).abs() < f32::EPSILON);
        assert!((cfg.sidebar_width_px - AppConfig::MAX_SIDEBAR_WIDTH_PX).abs() < f32::EPSILON);
        assert_eq!(cfg.decode_cache_mib, AppConfig::MIN_CACHE_MIB);
        assert_eq!(cfg.disk_cache_mib, 128);
        assert_eq!(
            cfg.custom_catalogs.first().map(|c| c.url.as_str()),
            Some("https://example.org/index.json")
        );
        assert_eq!(cfg.library_roots, vec!["D:\\Comics".to_owned()]);
    }

    #[test]
    fn catalog_ids_are_trimmed_before_reservation_and_deduplication() {
        let cfg = AppConfig {
            active_catalog: Some(" one ".into()),
            custom_catalogs: [" local ", " one ", "one"]
                .into_iter()
                .enumerate()
                .map(|(i, id)| CatalogSource {
                    id: id.into(),
                    name: "test".into(),
                    url: format!("https://example.org/{i}"),
                })
                .collect(),
            ..AppConfig::default()
        }
        .sanitized();
        assert_eq!(cfg.custom_catalogs.len(), 1);
        assert_eq!(cfg.custom_catalogs[0].id, "one");
        assert_eq!(cfg.active_catalog.as_deref(), Some("one"));
        assert_eq!(cfg.custom_catalogs[0].url, "https://example.org/1");
    }

    #[test]
    fn catalog_identity_uses_normalized_http_urls() {
        let entry = |id: &str, url: &str| CatalogSource {
            id: id.into(),
            name: id.into(),
            url: url.into(),
        };
        let cfg = AppConfig {
            custom_catalogs: vec![
                entry("one", " HTTPS://Example.org:443/a/../index.json#first "),
                entry("two", "https://example.org/index.json"),
                entry("two", "https://example.org/index.json?v=2"),
            ],
            ..AppConfig::default()
        }
        .sanitized();
        assert_eq!(cfg.custom_catalogs.len(), 2);
        assert_eq!(cfg.custom_catalogs[0].url, "https://example.org/index.json");
        assert!(cfg.custom_catalogs[1].url.ends_with("?v=2"));
    }

    #[test]
    fn sidebar_tab_round_trip_and_legacy_default() -> serde_json::Result<()> {
        assert_eq!(
            serde_json::from_str::<AppConfig>("{}")?.last_tab,
            SidebarTab::Library
        );
        for tab in [
            SidebarTab::Library,
            SidebarTab::Favorites,
            SidebarTab::History,
            SidebarTab::Explore,
            SidebarTab::Downloads,
            SidebarTab::Settings,
        ] {
            let config = AppConfig {
                last_tab: tab,
                ..AppConfig::default()
            };
            let saved = serde_json::to_value(config)?;
            assert_eq!(saved["last_tab"], format!("{tab:?}").to_lowercase());
            assert_eq!(serde_json::from_value::<AppConfig>(saved)?.last_tab, tab);
        }
        Ok(())
    }

    #[test]
    fn legacy_config_and_invalid_catalog_urls() -> serde_json::Result<()> {
        let cfg: AppConfig = serde_json::from_str("{}")?;
        assert_eq!(cfg.disk_cache_mib, 1024);
        assert_eq!(cfg.source_catalog_url, None);
        for url in [
            "https://user@host/index.json",
            "https://:pass@host/index.json",
            " ",
            "ftp://abc",
            "https://",
            "http:///x",
            "https://a b",
            "http://a:99999",
        ] {
            let cfg = AppConfig {
                disk_cache_mib: u32::MAX,
                source_catalog_url: Some(url.into()),
                ..AppConfig::default()
            }
            .sanitized();
            assert_eq!(cfg.source_catalog_url, None);
            assert_eq!(cfg.disk_cache_mib, 8192);
        }
        assert!(AppConfig::catalog_url("http://localhost:8888/index.json").is_some());
        Ok(())
    }
}
