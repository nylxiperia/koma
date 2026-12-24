use serde::{Deserialize, Serialize};

use crate::model::SourceId;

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
