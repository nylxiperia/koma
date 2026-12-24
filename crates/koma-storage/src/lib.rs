//! Persistent storage layer for Koma.
//!
//! - M1: Application directories and atomic JSON config persistence.
//! - M2: Local filesystem & archive (ZIP / CBZ / 7z) comic source loaders.
//! - M3: SQLite WAL library, reading progress, and BLAKE3 deduplicated favorite images.

pub mod config_store;
pub mod error;
pub mod paths;

pub use config_store::ConfigStore;
pub use error::{StorageError, StorageResult};
pub use paths::AppPaths;
