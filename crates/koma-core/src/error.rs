use thiserror::Error;

/// Domain-level errors shared across crates.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CoreError {
    #[error("comic not found: {0}")]
    ComicNotFound(String),

    #[error("chapter not found: {0}")]
    ChapterNotFound(String),

    #[error("page index {index} out of bounds (total {total})")]
    PageOutOfBounds { index: usize, total: usize },

    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("source storage: {0}")]
    Storage(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
