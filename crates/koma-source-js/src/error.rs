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

impl From<rquickjs::Error> for SourceJsError {
    fn from(value: rquickjs::Error) -> Self {
        Self::Script(value.to_string())
    }
}

impl From<rquickjs::CaughtError<'_>> for SourceJsError {
    fn from(value: rquickjs::CaughtError<'_>) -> Self {
        Self::Script(script_message(&value))
    }
}

pub(crate) fn script_message(err: &rquickjs::CaughtError<'_>) -> String {
    if let rquickjs::CaughtError::Value(value) = err
        && let Some(text) = value.as_string()
        && let Ok(message) = text.to_string()
    {
        return message;
    }
    err.to_string()
}

pub type SourceJsResult<T> = Result<T, SourceJsError>;
