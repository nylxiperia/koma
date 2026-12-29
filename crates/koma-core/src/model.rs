use serde::{Deserialize, Serialize};

/// Stable identifier of a comic source (e.g. `"local"` or a Venera source key).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceId(pub String);

impl SourceId {
    pub const LOCAL: &'static str = "local";

    pub fn local() -> Self {
        Self(Self::LOCAL.to_owned())
    }
}

/// Source-scoped comic identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ComicId {
    pub source_id: SourceId,
    pub raw_id: String,
}

/// Chapter identifier inside a comic.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChapterId(pub String);

impl ChapterId {
    /// Reserved for a single volume whose source expects a null episode ID.
    pub const IMPLICIT_SINGLE: &'static str = "__koma_single__";

    pub fn implicit_single() -> Self {
        Self(Self::IMPLICIT_SINGLE.to_owned())
    }
}

/// Stable identifier for a single page inside a chapter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageId {
    pub comic_id: ComicId,
    pub chapter_id: ChapterId,
    pub index: usize,
}

/// Stable identifier for a favorited individual image (BLAKE3 hex digest).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FavoriteImageId(pub String);

/// Lightweight card metadata shown in grids, explore feeds, categories, and search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComicSummary {
    pub id: ComicId,
    pub title: String,
    pub subtitle: Option<String>,
    pub cover: Option<PageLocation>,
    pub tags: Vec<String>,
}

/// Full comic metadata shown on the detail screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComicDetail {
    pub summary: ComicSummary,
    pub description: Option<String>,
    pub authors: Vec<String>,
    pub chapters: Vec<Chapter>,
}

/// A readable chapter/volume inside a comic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub id: ChapterId,
    pub title: String,
    #[serde(default)]
    pub group: Option<String>,
    pub order: usize,
    pub page_count: Option<usize>,
}

/// Where the raw encoded bytes of a comic page live.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageLocation {
    /// Direct image file on the local filesystem.
    LocalFile { path: String },
    /// Entry inside a local archive (ZIP / CBZ / 7z) read without extracting to disk.
    ArchiveEntry {
        archive_path: String,
        entry_name: String,
    },
    /// Remote HTTP(S) image managed by a comic source.
    RemoteUrl { source_id: SourceId, url: String },
}

/// Reference to a single page returned by a chapter loader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRef {
    pub index: usize,
    pub location: PageLocation,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Persisted reading position for a comic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadingProgress {
    #[serde(default)]
    pub comic_title: Option<String>,
    #[serde(default)]
    pub chapter_title: Option<String>,
    #[serde(default)]
    pub cover: Option<PageLocation>,
    #[serde(default)]
    pub total_pages: Option<usize>,
    pub comic_id: ComicId,
    pub chapter_id: ChapterId,
    pub page_index: usize,
    /// Normalized scroll offset within the current page or strip (`0.0..=1.0`).
    pub scroll_fraction: f32,
    pub updated_at_unix: i64,
}

/// User-favorited comic entry stored in the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteComic {
    pub summary: ComicSummary,
    pub added_at_unix: i64,
    pub group_name: Option<String>,
}

/// User-favorited individual page saved into the persistent local image gallery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteImage {
    pub id: FavoriteImageId,
    pub local_file_path: String,
    pub source_comic_id: Option<ComicId>,
    pub source_comic_title: Option<String>,
    pub source_chapter_id: Option<ChapterId>,
    pub source_page_index: Option<usize>,
    pub width: u32,
    pub height: u32,
    pub added_at_unix: i64,
}

/// Generic paginated result compatible with both page-number and cursor-based sources
/// (matching Venera's `load(page)` and `loadNext(next)` conventions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePageResult<T> {
    pub items: Vec<T>,
    pub page: u32,
    pub max_page: Option<u32>,
    pub next_cursor: Option<String>,
}

/// Named shelf/section on a source's explore/recommend/latest screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExploreSection {
    pub title: String,
    pub comics: Vec<ComicSummary>,
    pub view_more_target: Option<String>,
}

/// Named group of category tags on a source's category screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryGroup {
    pub name: String,
    pub items: Vec<CategoryItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryItem {
    pub label: String,
    /// Category name or search query, if different from the displayed label.
    pub target: Option<String>,
    /// Navigation attributes supplied by the source, including any extra filters.
    pub attributes: Option<serde_json::Value>,
    pub param: Option<String>,
    pub triggers_search: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExplorePageKind {
    SinglePageWithMultiPart,
    MultiPartPage,
    MultiPageComicList,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplorePageSpec {
    pub index: usize,
    pub title: String,
    pub kind: ExplorePageKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExploreContent {
    Sections(Vec<ExploreSection>),
    Paged(SourcePageResult<ComicSummary>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChoice {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryOptionGroup {
    pub options: Vec<OptionChoice>,
    pub show_when: Option<Vec<String>>,
    pub not_show_when: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryCatalog {
    pub title: String,
    pub groups: Vec<CategoryGroup>,
    pub option_groups: Vec<CategoryOptionGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptionGroup {
    pub label: String,
    pub options: Vec<OptionChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceAccountSpec {
    pub has_password_login: bool,
    #[serde(default)]
    pub cookie_fields: Vec<String>,
    pub has_webview_login: bool,
    pub has_logout: bool,
    pub register_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteFolder {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FavoriteFoldersResult {
    pub folders: Vec<FavoriteFolder>,
    pub favorited: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceSettingKind {
    Select { options: Vec<OptionChoice> },
    Input { validator: Option<String> },
    Switch,
    Callback { button_text: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSettingSpec {
    pub key: String,
    pub title: String,
    pub kind: SourceSettingKind,
    pub default_value: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCatalogEntry {
    pub key: String,
    pub name: String,
    pub file_name: String,
    pub version: String,
    pub description: Option<String>,
    pub download_url: String,
    #[serde(default)]
    pub catalog_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledSourceRecord {
    pub id: SourceId,
    pub name: String,
    pub version: String,
    pub script_file: String,
    pub source_url: Option<String>,
    pub enabled: bool,
    pub added_at_unix: i64,
    #[serde(default)]
    pub sort_order: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl DownloadStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn decode(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "downloading" => Some(Self::Downloading),
            "paused" => Some(Self::Paused),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadTask {
    pub comic_id: ComicId,
    pub chapter_id: ChapterId,
    pub comic_title: String,
    pub chapter_title: String,
    pub total_pages: usize,
    pub completed_pages: usize,
    pub status: DownloadStatus,
    pub local_dir: String,
    pub error: Option<String>,
    pub updated_at_unix: i64,
}
