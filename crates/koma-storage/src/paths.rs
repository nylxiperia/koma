use std::path::{Path, PathBuf};

use directories::ProjectDirs;

use crate::error::{StorageError, StorageResult};

/// Resolved filesystem locations owned by Koma.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    /// Resolves standard per-user Windows directories (`AppData\Roaming\koma` & `AppData\Local\koma`).
    pub fn discover() -> StorageResult<Self> {
        let dirs = ProjectDirs::from("app", "koma", "koma").ok_or(StorageError::MissingAppDir)?;
        Ok(Self {
            config_dir: dirs.config_dir().to_path_buf(),
            data_dir: dirs.data_local_dir().to_path_buf(),
            cache_dir: dirs.cache_dir().to_path_buf(),
        })
    }

    /// Creates an isolated path set rooted at a custom directory (useful for tests or portable mode).
    pub fn under_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    pub fn library_db(&self) -> PathBuf {
        self.data_dir.join("library.sqlite")
    }

    pub fn favorite_images_dir(&self) -> PathBuf {
        self.data_dir.join("favorite_images")
    }

    pub fn sources_dir(&self) -> PathBuf {
        self.data_dir.join("sources")
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.data_dir.join("downloads")
    }

    pub fn thumbnail_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("thumbnails")
    }

    pub fn ensure_all(&self) -> StorageResult<()> {
        for dir in [
            &self.config_dir,
            &self.data_dir,
            &self.cache_dir,
            &self.favorite_images_dir(),
            &self.downloads_dir(),
            &self.sources_dir(),
            &self.thumbnail_cache_dir(),
        ] {
            std::fs::create_dir_all(dir).map_err(|source| StorageError::Io {
                path: dir.clone(),
                source,
            })?;
        }
        Ok(())
    }
}
