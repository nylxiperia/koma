use std::{
    fs, io,
    path::{Path, PathBuf},
};

use directories::BaseDirs;

use crate::error::{StorageError, StorageResult};

/// The OS releases the exclusive lock when this handle closes. Keep the lock
/// file in place so all instances continue to lock the same file.
#[must_use = "keep the guard alive while using the data directory"]
#[derive(Debug)]
pub struct ProcessLock {
    _file: fs::File,
}

impl ProcessLock {
    pub(crate) fn acquire(path: &Path, busy: &'static str) -> StorageResult<Self> {
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| StorageError::io(path, e))?;
        file.try_lock().map_err(|error| {
            let cause = match error {
                fs::TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, busy),
                fs::TryLockError::Error(e) => e,
            };
            StorageError::io(path, cause)
        })?;
        Ok(Self { _file: file })
    }
}

/// Resolved filesystem locations owned by Koma.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl AppPaths {
    /// Resolves Koma's unified per-user Windows data root (`%LOCALAPPDATA%\Koma`).
    pub fn discover() -> StorageResult<Self> {
        let base = BaseDirs::new().ok_or(StorageError::MissingAppDir)?;
        Ok(Self::under_root(base.data_local_dir().join("Koma")))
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

    /// Acquire before opening writable stores and hold until shutdown.
    pub fn lock_data_root(&self) -> StorageResult<ProcessLock> {
        let root = self.data_dir.parent().ok_or(StorageError::MissingAppDir)?;
        fs::create_dir_all(root).map_err(|e| StorageError::io(root, e))?;
        ProcessLock::acquire(
            &root.join("koma.lock"),
            "Koma data directory is already in use by another instance",
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_lock_is_exclusive_per_root_until_drop() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let a = AppPaths::under_root(tmp.path().join("a"));
        let b = AppPaths::under_root(tmp.path().join("b"));
        let first = a.lock_data_root()?;
        let _other = b.lock_data_root()?;
        assert!(matches!(a.clone().lock_data_root(),
            Err(StorageError::Io { path, source }) if path == tmp.path().join("a/koma.lock")
                && source.kind() == io::ErrorKind::WouldBlock));
        drop(first);
        let _again = a.lock_data_root()?;
        Ok(())
    }
}
