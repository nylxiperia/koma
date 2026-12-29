//! Persistent storage layer for Koma.
//!
//! - M1: Application directories and atomic JSON config persistence.
//! - M2: Local filesystem & archive (ZIP / CBZ / 7z) comic source loaders.
//! - M3: SQLite WAL library, reading progress, and BLAKE3 deduplicated favorite images.

mod archive;
pub mod config_store;
mod disk_cache;
pub mod downloads;
pub mod error;
mod fs_util;
pub mod library_db;
pub mod local_source;
pub mod natural;
pub mod paths;

pub use config_store::ConfigStore;
pub use disk_cache::{DiskCache, DiskCacheStats};
pub use error::{StorageError, StorageResult};
pub use library_db::{FavoriteImageMeta, LibraryDb};
pub use local_source::{
    LocalPageReader, content_hash_hex, is_supported_archive, is_supported_image,
    load_chapter_pages, load_comic_detail, read_page_bytes, scan_roots,
};
pub use natural::natural_cmp;
pub use paths::{AppPaths, ProcessLock};
