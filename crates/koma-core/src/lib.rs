//! Pure domain models, configuration schemas, source abstractions, and reader
//! state machines for Koma.
//!
//! This crate intentionally has zero UI, filesystem, database, or network
//! dependencies so all core invariants remain fast and deterministic to test.

pub mod config;
pub mod error;
pub mod model;
pub mod reader;
pub mod source;

pub use config::{
    AppConfig, CatalogSource, FontConfig, ReadingAxis, ReadingDirection, ReadingMode, SidebarTab,
    ThemeMode, ThemeStyle, WindowState,
};
pub use error::{CoreError, CoreResult};
pub use model::{
    CategoryCatalog, CategoryGroup, CategoryItem, CategoryOptionGroup, Chapter, ChapterId,
    ComicDetail, ComicId, ComicSummary, DownloadStatus, DownloadTask, ExploreContent,
    ExplorePageKind, ExplorePageSpec, ExploreSection, FavoriteComic, FavoriteFolder,
    FavoriteFoldersResult, FavoriteImage, FavoriteImageId, InstalledSourceRecord, OptionChoice,
    PageLocation, PageRef, ReadingProgress, SearchOptionGroup, SourceAccountSpec,
    SourceCatalogEntry, SourceId, SourcePageResult, SourceSettingKind, SourceSettingSpec,
};
pub use reader::{ReaderSnapshot, ReaderState};
pub use source::{
    COOKIE_STORE_KEY, SourceCapabilities, SourceDescriptor, SourceKind, SourceStateStore,
};
