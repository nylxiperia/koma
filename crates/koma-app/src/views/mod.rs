mod detail;
mod dialogs;
mod downloads;
mod dropdown;
mod explore;
mod favorites;
mod grid;
mod history;
mod input;
mod library;
mod mode_picker;
mod pages;
pub(crate) mod persistence;
mod reader;
mod shell;

pub use shell::AppShell;

#[cfg(test)]
fn test_source(id: &koma_core::SourceId) -> crate::sources::SourceInfo {
    use crate::sources::SourceInfo;
    use koma_core::{SourceDescriptor, SourceKind};
    SourceInfo {
        descriptor: SourceDescriptor {
            id: id.clone(),
            name: id.0.clone(),
            version: "1".into(),
            kind: SourceKind::VeneraJs,
            capabilities: koma_core::SourceCapabilities::default(),
        },
        local_favorites: None,
        settings: vec![],
        pages: vec![],
        search: vec![],
        account: koma_core::SourceAccountSpec::default(),
        account_status: crate::sources::AccountStatus::default(),
    }
}
