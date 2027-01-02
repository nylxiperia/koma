//! Persistent storage layer for Koma.
//!
//! - Application directories and atomic JSON config persistence.
//! - SQLite WAL library, reading progress, offline downloads, and BLAKE3 deduplicated favorite images.

pub mod config_store;
mod disk_cache;
pub mod downloads;
pub mod error;
mod fs_util;
pub mod library_db;
pub mod natural;
pub mod paths;

pub use config_store::ConfigStore;
pub use disk_cache::{DiskCache, DiskCacheStats};
pub use error::{StorageError, StorageResult};
pub use fs_util::{content_hash_hex, read_page_bytes};
pub use library_db::{FavoriteImageMeta, LibraryDb};
pub use natural::natural_cmp;
pub use paths::{AppPaths, ProcessLock};
