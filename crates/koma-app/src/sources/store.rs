#[cfg(windows)]
use super::cred;
use anyhow::Result;
use koma_core::{CoreError, CoreResult, InstalledSourceRecord, SourceStateStore};
use koma_storage::LibraryDb;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

pub(super) struct SourceStore(pub(super) Arc<LibraryDb>);

impl SourceStateStore for SourceStore {
    fn load_data(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        let value = self.0.load_data(source, key)?;
        #[cfg(windows)]
        if let Some(raw) = &value {
            if cred::wrapped(raw) {
                return match cred::unprotect(raw) {
                    Ok(plain) => Ok(Some(plain)),
                    Err(error) => {
                        eprintln!(
                            "Cannot decrypt stored data for {source}, treating as missing: {error}"
                        );
                        Ok(None)
                    }
                };
            }
            let migrated = cred::protect(raw)
                .and_then(|protected| self.0.migrate_source_data(source, key, raw, &protected));
            if let Err(error) = migrated {
                eprintln!("Migrating stored data for {source}: {error}");
            }
        }
        Ok(value)
    }

    fn save_data(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        #[cfg(windows)]
        let protected = cred::protect(value)?;
        #[cfg(windows)]
        let value = &protected;
        self.0.save_data(source, key, value)
    }

    fn delete_data(&self, source: &str, key: &str) -> CoreResult<()> {
        // Cookie validation can log out during initialization, before a
        // runtime is published. Retire authenticated images before the delete
        // so even an interrupted startup cannot reuse that namespace.
        if key == "account" {
            self.0
                .bump_cache_generation(source)
                .map_err(|e| koma_core::CoreError::Storage(e.to_string()))?;
        }
        self.0.delete_data(source, key)
    }

    fn load_setting(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        self.0.load_setting(source, key)
    }

    fn save_setting(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.0.save_setting(source, key, value)
    }
}

#[derive(Default)]
struct Staged {
    // A tombstone records an explicit deletion for commit.
    data: HashMap<String, Option<Value>>,
    settings: HashMap<String, Value>,
}

// The JS bridge binds each worker to one trusted source key. Keep its store
// alive across publication so init runs once, including any timers it started.
pub(super) struct SwitchableSourceStore {
    phase: RwLock<StorePhase>,
}

enum StorePhase {
    Isolated(Staged),
    Live(SourceStore),
    Retired,
}

impl SwitchableSourceStore {
    pub(super) fn new() -> Self {
        Self {
            phase: RwLock::new(StorePhase::Isolated(Staged::default())),
        }
    }

    pub(super) fn live(store: SourceStore) -> Self {
        Self {
            phase: RwLock::new(StorePhase::Live(store)),
        }
    }

    fn retired() -> CoreError {
        CoreError::Storage("漫画源已停用或已替换。".into())
    }

    pub(super) fn retire(&self) {
        *self
            .phase
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = StorePhase::Retired;
    }

    // Drain in-flight access before the SQLite transaction. A failed commit
    // must leave the original worker live, without an intervening write gap.
    pub(super) fn retire_on_commit(&self, commit: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut phase = self
            .phase
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        commit()?;
        *phase = StorePhase::Retired;
        Ok(())
    }

    pub(super) fn commit_to_live(
        &self,
        store: SourceStore,
        record: &InstalledSourceRecord,
        catalog: Option<&str>,
        expected: Option<(&InstalledSourceRecord, Option<&str>)>,
    ) -> Result<()> {
        let mut phase = self
            .phase
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let StorePhase::Isolated(staged) = &*phase else {
            anyhow::bail!("漫画源已提交。");
        };
        #[cfg(windows)]
        let data = staged
            .data
            .iter()
            .map(|(k, v)| Ok((k.clone(), v.as_ref().map(cred::protect).transpose()?)))
            .collect::<CoreResult<HashMap<_, _>>>()?;
        #[cfg(not(windows))]
        let data = &staged.data;
        #[cfg(windows)]
        let data = &data;
        store
            .0
            .commit_source_install_checked(record, catalog, data, &staged.settings, expected)?;
        *phase = if record.enabled {
            StorePhase::Live(store)
        } else {
            StorePhase::Retired
        };
        Ok(())
    }

    fn write_data(&self, source: &str, key: &str, value: Option<&Value>) -> CoreResult<()> {
        match &mut *self
            .phase
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            StorePhase::Isolated(staged) => {
                staged.data.insert(key.to_owned(), value.cloned());
                Ok(())
            }
            StorePhase::Retired => Err(Self::retired()),
            StorePhase::Live(store) => match value {
                Some(value) => store.save_data(source, key, value),
                None => store.delete_data(source, key),
            },
        }
    }
}

impl SourceStateStore for SwitchableSourceStore {
    fn load_data(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        match &*self
            .phase
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            StorePhase::Isolated(staged) => Ok(staged.data.get(key).cloned().flatten()),
            StorePhase::Retired => Err(Self::retired()),
            StorePhase::Live(store) => store.load_data(source, key),
        }
    }

    fn save_data(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.write_data(source, key, Some(value))
    }

    fn delete_data(&self, source: &str, key: &str) -> CoreResult<()> {
        self.write_data(source, key, None)
    }

    fn load_setting(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        match &*self
            .phase
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            StorePhase::Isolated(staged) => Ok(staged.settings.get(key).cloned()),
            StorePhase::Retired => Err(Self::retired()),
            StorePhase::Live(store) => store.load_setting(source, key),
        }
    }

    fn save_setting(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        match &mut *self
            .phase
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            StorePhase::Isolated(staged) => {
                staged.settings.insert(key.to_owned(), value.clone());
                Ok(())
            }
            StorePhase::Retired => Err(Self::retired()),
            StorePhase::Live(store) => store.save_setting(source, key, value),
        }
    }
}
