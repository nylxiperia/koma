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
    pub order: usize,
    pub page_count: Option<usize>,
    pub is_downloaded: bool,
}

/// Where the raw encoded bytes of a comic page live.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PageLocation {
    /// Direct image file on the local filesystem.
    LocalFile { path: String },
    /// Entry inside a local archive (ZIP / CBZ / 7z) read without extracting to disk.
    ArchiveEntry { archive_path: String, entry_name: String },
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
    pub param: Option<String>,
    pub triggers_search: bool,
}
