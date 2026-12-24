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

pub use config::{AppConfig, FontConfig, ReadingAxis, ReadingMode, ThemeMode};
pub use error::{CoreError, CoreResult};
pub use model::{
    CategoryGroup, Chapter, ChapterId, ComicDetail, ComicId, ComicSummary, ExploreSection,
    FavoriteComic, FavoriteImage, FavoriteImageId, PageLocation, PageRef, ReadingProgress,
    SourceId, SourcePageResult,
};
pub use reader::{ReaderSnapshot, ReaderState};
pub use source::{SourceCapabilities, SourceDescriptor, SourceKind};
