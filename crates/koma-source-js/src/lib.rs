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

pub use catalog::{fetch_source_script, parse_venera_index};
pub use error::{SourceJsError, SourceJsResult};
pub use http::HttpClient;
