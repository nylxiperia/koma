use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("unable to determine application data directory")]
    MissingAppDir,

    #[error("library database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("library database lock poisoned")]
    DatabaseLockPoisoned,

    #[error("unsupported library schema version: {0}")]
    UnsupportedSchema(i64),

    #[error("local source credentials remain after logout")]
    SourceAuthNotCleared,

    #[error("installed source changed during update")]
    StaleSourceUpdate,

    #[error("source order must contain every installed source exactly once")]
    InvalidSourceOrder,

    #[error("failed to serialize or parse comic metadata: {0}")]
    ComicMetadata(#[from] serde_json::Error),

    #[error("invalid favorite image: {0}")]
    InvalidFavoriteImage(String),

    #[error("failed to read archive {path}: {message}")]
    Archive { path: PathBuf, message: String },

    #[error("invalid or empty local comic: {0}")]
    InvalidComic(String),

    #[error("invalid or empty local chapter: {0}")]
    InvalidChapter(String),

    #[error("the local page reader cannot load remote URLs")]
    UnsupportedLocation,

    #[error("failed to access path {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to serialize or parse configuration at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

pub type StorageResult<T> = Result<T, StorageError>;

impl StorageError {
    pub(crate) fn io(path: &std::path::Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}
