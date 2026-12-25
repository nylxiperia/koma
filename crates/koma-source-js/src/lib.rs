//! Venera comic sources executed by a dedicated `QuickJS` worker per source.
mod bridge;
pub mod catalog;
mod convert;
pub mod error;
mod html;
pub mod http;
mod image_ops;
mod jobs;
pub mod runtime;
pub use runtime::VeneraSource;

pub use catalog::{
    VENERA_OFFICIAL_INDEX_URL, fetch_source_script, fetch_venera_catalog, parse_venera_index,
};
pub use error::{SourceJsError, SourceJsResult};
pub use http::HttpClient;
