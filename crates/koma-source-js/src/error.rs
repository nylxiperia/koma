use thiserror::Error;

#[derive(Debug, Error)]
pub enum SourceJsError {
    #[error("JavaScript: {0}")]
    Script(String),
    #[error("Invalid source data: {0}")]
    Invalid(String),
    #[error("Source operation {0} timed out")]
    Timeout(&'static str),
    #[error("Source worker stopped")]
    Stopped,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Image(#[from] image::ImageError),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
}

impl From<boa_engine::JsError> for SourceJsError {
    fn from(value: boa_engine::JsError) -> Self {
        Self::Script(value.to_string())
    }
}

pub type SourceJsResult<T> = Result<T, SourceJsError>;
