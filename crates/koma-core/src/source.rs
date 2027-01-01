use serde::{Deserialize, Serialize};

use crate::{CoreResult, model::SourceId};
use serde_json::Value;

/// Reserved `source_kv` key storing serialized HTTP cookies for a source.
pub const COOKIE_STORE_KEY: &str = "__koma_cookies";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    LocalFilesystem,
    VeneraJs,
}

/// Declares which browsing screens a source exposes so the UI renders only
/// what the active source actually supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceCapabilities {
    pub explore: bool,
    pub latest: bool,
    pub categories: bool,
    pub search: bool,
    pub downloadable: bool,
    #[serde(default)]
    pub account_login: bool,
    #[serde(default)]
    pub account_cookies: bool,
    #[serde(default)]
    pub account_webview: bool,
    #[serde(default)]
    pub favorites: bool,
    /// An interrupted init may have prevented registration of native favorites.
    #[serde(default)]
    pub favorites_unconfirmed: bool,
    #[serde(default)]
    pub favorites_multi_folder: bool,
    #[serde(default)]
    pub favorites_modifiable: bool,
    #[serde(default)]
    pub favorites_can_add_folder: bool,
    #[serde(default)]
    pub favorites_can_delete_folder: bool,
}

/// Metadata describing an installed source (local or Venera `.js`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDescriptor {
    pub id: SourceId,
    pub name: String,
    pub version: String,
    pub kind: SourceKind,
    pub capabilities: SourceCapabilities,
}

/// Persistent, source-scoped data and user overrides. Missing overrides use script defaults.
pub trait SourceStateStore: Send + Sync {
    fn load_data(&self, source_key: &str, data_key: &str) -> CoreResult<Option<Value>>;
    fn save_data(&self, source_key: &str, data_key: &str, value: &Value) -> CoreResult<()>;
    fn delete_data(&self, source_key: &str, data_key: &str) -> CoreResult<()>;
    fn load_setting(&self, source_key: &str, setting_key: &str) -> CoreResult<Option<Value>>;
    fn save_setting(&self, source_key: &str, setting_key: &str, value: &Value) -> CoreResult<()>;
}
