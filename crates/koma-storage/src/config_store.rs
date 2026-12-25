use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use koma_core::AppConfig;

use crate::error::{StorageError, StorageResult};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomic JSON persistence for [`AppConfig`].
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads config from disk. Returns [`AppConfig::default`] when the file does not exist yet.
    pub fn load(&self) -> StorageResult<AppConfig> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AppConfig::default());
            }
            Err(source) => {
                return Err(StorageError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        };

        let parsed: AppConfig =
            serde_json::from_str(&content).map_err(|source| StorageError::Json {
                path: self.path.clone(),
                source,
            })?;
        Ok(parsed.sanitized())
    }

    /// Persists config using a temp file + rename in the same directory so crashes
    /// never leave a half-written JSON file.
    pub fn save(&self, config: &AppConfig) -> StorageResult<()> {
        let sanitized = config.clone().sanitized();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StorageError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let payload =
            serde_json::to_string_pretty(&sanitized).map_err(|source| StorageError::Json {
                path: self.path.clone(),
                source,
            })?;

        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let tmp_path = self
            .path
            .with_file_name(format!("{file_name}.{pid}.{seq}.tmp"));
        std::fs::write(&tmp_path, payload.as_bytes()).map_err(|source| StorageError::Io {
            path: tmp_path.clone(),
            source,
        })?;

        // Replace target after the unique temp file is completely written.
        // If rename fails on Windows because target already exists, remove and retry once.
        let rename_res = std::fs::rename(&tmp_path, &self.path).or_else(|_| {
            if self.path.exists() {
                std::fs::remove_file(&self.path)?;
            }
            std::fs::rename(&tmp_path, &self.path)
        });
        if let Err(source) = rename_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StorageError::Io {
                path: self.path.clone(),
                source,
            });
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use koma_core::{FontConfig, ReadingMode, ThemeMode};

    use super::*;
    use crate::paths::AppPaths;

    #[test]
    fn missing_file_returns_default_config() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let paths = AppPaths::under_root(tmp.path());
        let store = ConfigStore::new(paths.config_file());

        let loaded = store.load()?;
        assert_eq!(loaded, AppConfig::default());
        Ok(())
    }

    #[test]
    fn migrates_legacy_catalog_and_filters_unsafe_indexes() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = tempfile::tempdir()?;
        let store = ConfigStore::new(tmp.path().join("config.json"));
        std::fs::write(
            store.path(),
            r#"{"source_catalog_url":"https://example.org/index.json"}"#,
        )?;
        let mut cfg = store.load()?;
        assert_eq!(cfg.custom_catalogs.len(), 1);
        assert_eq!(
            cfg.active_catalog.as_ref(),
            Some(&cfg.custom_catalogs[0].id)
        );
        for (id, url) in [
            ("second", "http://localhost/index"),
            ("bad", "https://u:p@host/index"),
            ("file", "file:///index"),
        ] {
            cfg.custom_catalogs.push(koma_core::CatalogSource {
                id: id.into(),
                name: id.into(),
                url: url.into(),
            });
        }
        cfg.active_catalog = Some("bad".into());
        store.save(&cfg)?;
        let loaded = store.load()?;
        assert_eq!(loaded.custom_catalogs.len(), 2);
        assert!(loaded.active_catalog.is_none());
        assert!(!std::fs::read_to_string(store.path())?.contains("u:p"));
        Ok(())
    }

    #[test]
    fn round_trip_save_and_overwrite() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let paths = AppPaths::under_root(tmp.path());
        let store = ConfigStore::new(paths.config_file());

        let first = AppConfig {
            theme: ThemeMode::Dark,
            theme_style: koma_core::ThemeStyle::Flexoki,
            font: FontConfig {
                ui_family: Some("LXGW Neo XiHei Plus".to_owned()),
                base_size_px: 15.0,
            },
            default_reading_mode: ReadingMode::VerticalContinuous,
            sidebar_collapsed: true,
            sidebar_width_px: 210.0,
            library_roots: vec!["D:\\Manga".to_owned()],
            decode_cache_mib: 1024,
            disk_cache_mib: 2048,
            source_catalog_url: Some("https://example.org/index.json".into()),
            ..AppConfig::default()
        }
        .sanitized();
        store.save(&first)?;
        assert_eq!(store.load()?, first);

        let second = AppConfig {
            theme: ThemeMode::Light,
            ..first
        };
        store.save(&second)?;
        assert_eq!(store.load()?, second);
        Ok(())
    }
}
