//! Synchronous entry points for background jobs. No registry lock spans a JS call.
#[cfg(windows)]
mod cred;
mod install;
mod metadata;
mod store;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
pub use install::{Change, ImportOutcome, newer_version};
use koma_core::{
    ChapterId, ComicDetail, ComicId, ComicSummary, ExplorePageSpec, FavoriteFoldersResult,
    InstalledSourceRecord, PageLocation, PageRef, SearchOptionGroup, SourceAccountSpec,
    SourceCatalogEntry, SourceDescriptor, SourceId, SourcePageResult, SourceSettingSpec,
    SourceStateStore,
};
use koma_source_js::{HttpClient, VeneraSource};
use koma_storage::LibraryDb;
pub(crate) use metadata::reusable_location;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use store::{SourceStore, SwitchableSourceStore};
use tokio::runtime::Runtime;

// Initialization uses a live store before the worker is ready. Serialize
// registration, publication and retirement, but never hold the lock across JS.
type Starting = HashMap<SourceId, Arc<SwitchableSourceStore>>;

#[derive(Clone)]
pub struct SourceManager {
    pub(crate) runtime: Arc<Runtime>,
    http: Arc<HttpClient>,
    db: Arc<LibraryDb>,
    sources_dir: PathBuf,
    source_epochs: Arc<papaya::HashMap<SourceId, i64>>,
    metadata: Arc<metadata::MetadataCache>,
    starting: Arc<Mutex<Starting>>,
    registry: Arc<papaya::HashMap<SourceId, LoadedSource>>,
}

#[derive(Clone)]
pub(crate) struct LoadedSource {
    pub source: VeneraSource,
    store: Arc<SwitchableSourceStore>,
    pub epoch: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountStatus {
    pub logged_in: bool,
    pub username: Option<String>,
}

pub struct SourceInfo {
    pub descriptor: SourceDescriptor,
    pub settings: Vec<SourceSettingSpec>,
    pub pages: Vec<ExplorePageSpec>,
    pub search: Vec<SearchOptionGroup>,
    pub account: SourceAccountSpec,
    pub account_status: AccountStatus,
    /// Absent for sources with native favorites, even when logged out or offline.
    pub local_favorites: Option<Result<Vec<ComicSummary>, String>>,
}

fn uses_local_favorites(descriptor: &SourceDescriptor) -> bool {
    let caps = descriptor.capabilities;
    descriptor.kind == koma_core::SourceKind::VeneraJs
        && descriptor.id.0 != SourceId::LOCAL
        && !(caps.favorites_unconfirmed
            || caps.favorites
            || caps.favorites_modifiable
            || caps.favorites_multi_folder
            || caps.favorites_can_add_folder
            || caps.favorites_can_delete_folder)
}

impl SourceManager {
    #[cfg(test)]
    pub fn use_loopback(&mut self, address: std::net::SocketAddr) -> Result<()> {
        self.http = Arc::new(HttpClient::for_loopback(address)?);
        Ok(())
    }

    pub fn new(db: LibraryDb, sources_dir: &Path) -> Result<Self> {
        fs::create_dir_all(sources_dir)?;
        Ok(Self {
            runtime: Arc::new(Runtime::new()?),
            http: Arc::new(HttpClient::new()?),
            source_epochs: db.source_epochs(),
            db: Arc::new(db),
            sources_dir: sources_dir.canonicalize()?,
            starting: Arc::default(),
            registry: Arc::default(),
            metadata: Arc::default(),
        })
    }

    pub fn installed(&self) -> Result<Vec<InstalledSourceRecord>> {
        Ok(self.db.list_installed_sources()?)
    }

    pub fn reorder(&self, order: &[SourceId]) -> Result<Vec<InstalledSourceRecord>> {
        self.db.reorder_installed_sources(order)?;
        self.installed()
    }

    pub fn is_source_rate_limited(&self, id: &SourceId) -> bool {
        self.registry
            .pin()
            .get(id)
            .is_some_and(|loaded| loaded.source.is_rate_limited())
    }

    pub fn source(&self, id: &SourceId) -> Result<VeneraSource> {
        Ok(self.source_and_epoch(id)?.source)
    }

    pub(crate) fn source_and_epoch(&self, id: &SourceId) -> Result<LoadedSource> {
        self.registry
            .pin()
            .get(id)
            .cloned()
            .with_context(|| format!("漫画源「{}」未安装、未启用或尚未加载。", id.0))
    }

    fn starting(&self) -> MutexGuard<'_, Starting> {
        self.starting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish(&self, source: VeneraSource, store: Arc<SwitchableSourceStore>) -> SourceInfo {
        let descriptor = source.descriptor();
        let account = source.account_spec();
        let account_status =
            self.account_status_from_db(&descriptor.id, account.has_password_login);
        let local_favorites = uses_local_favorites(&descriptor).then(|| {
            self.db
                .list_source_favorite_comics(&descriptor.id)
                .map_err(|error| error.to_string())
        });
        let info = SourceInfo {
            local_favorites,
            descriptor,
            settings: source.settings_schema(),
            pages: source.explore_pages(),
            search: source.search_options(),
            account,
            account_status,
        };
        let epoch = self.cache_generation(&info.descriptor.id);
        self.registry.pin().insert(
            info.descriptor.id.clone(),
            LoadedSource {
                source,
                store,
                epoch,
            },
        );
        info
    }

    pub(crate) fn account_status_from_db(
        &self,
        id: &SourceId,
        has_password_login: bool,
    ) -> AccountStatus {
        let store = self.store();
        let load = |key| {
            store.load_data(&id.0, key).unwrap_or_else(|error| {
                eprintln!("Reading source {key}: {error}");
                None
            })
        };
        let account = load("account");
        let token = load("token");
        let present = |v: &Option<Value>| {
            v.as_ref()
                .is_some_and(|v| !v.is_null() && v != "" && v != false)
        };
        let username = has_password_login
            .then(|| {
                account
                    .as_ref()
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .flatten();
        AccountStatus {
            logged_in: present(&account) || present(&token),
            username,
        }
    }

    fn retire_on_commit(
        &self,
        starting: &mut Starting,
        id: &SourceId,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let current = self.registry.pin().get(id).cloned();
        let commit = || match starting.get(id) {
            Some(store) => store.retire_on_commit(commit),
            None => commit(),
        };
        if let Some(loaded) = current {
            // Cookie persistence takes the writer before accessing its store.
            loaded
                .source
                .retire_on_commit(|| loaded.store.retire_on_commit(commit))?;
            self.registry.pin().remove(id);
        } else {
            commit()?;
        }
        starting.remove(id);
        self.metadata
            .details
            .invalidate(|(comic, _)| &comic.source_id == id);
        self.metadata
            .pages
            .invalidate(|(comic, _, _)| &comic.source_id == id);
        Ok(())
    }

    fn discard(source: &VeneraSource, store: &SwitchableSourceStore) {
        store.retire();
        source.detach_cookies();
    }

    fn check_record(&self, record: &InstalledSourceRecord) -> Result<()> {
        // Reordering during startup is harmless, a new script or toggle is not.
        ensure!(
            self.installed()?.iter().any(|r| r.id == record.id
                && r.script_file == record.script_file
                && r.enabled == record.enabled),
            "漫画源已移除或已更改，请重试。"
        );
        Ok(())
    }

    fn start_installed(&self, record: &InstalledSourceRecord) -> Result<SourceInfo> {
        let id = &record.id;
        let store = Arc::new(SwitchableSourceStore::live(self.store()));
        let script = {
            let mut starting = self.starting();
            self.check_record(record)?;
            ensure!(!starting.contains_key(id), "该漫画源正在启动，请稍后重试。");
            let script = fs::read_to_string(self.managed_path(record)?)?;
            starting.insert(id.clone(), store.clone());
            script
        };
        let result = self.runtime.block_on(VeneraSource::load_from_script(
            id.clone(),
            script,
            store.clone(),
            self.http.clone(),
        ));
        let mut starting = self.starting();
        let current = starting.get(id).is_some_and(|s| Arc::ptr_eq(s, &store));
        if current {
            starting.remove(id);
        }
        let source = result.inspect_err(|_| store.retire())?;
        let activate = || -> Result<()> {
            ensure!(current, "漫画源已停用或已替换。");
            self.check_record(record)?;
            if !record.enabled {
                ensure!(
                    self.db.set_installed_source_enabled(&id.0, true)?,
                    "漫画源已移除。"
                );
            }
            Ok(())
        };
        if let Err(error) = self.retire_on_commit(&mut starting, id, activate) {
            Self::discard(&source, &store);
            return Err(error);
        }
        Ok(self.publish(source, store))
    }

    pub fn restore(&self, record: &InstalledSourceRecord) -> Result<SourceInfo> {
        ensure!(record.enabled, "漫画源已停用。");
        self.start_installed(record)
    }

    pub fn catalog(&self, url: &str) -> Result<Vec<SourceCatalogEntry>> {
        Ok(self.runtime.block_on(self.http.fetch_catalog(url))?)
    }

    fn store(&self) -> SourceStore {
        SourceStore(self.db.clone())
    }

    pub fn cache_generation(&self, id: &SourceId) -> i64 {
        self.source_epochs
            .pin()
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    // Source mutations are serialized by the shell. Publish an updated
    // namespace only for the runtime that handled this mutation.
    fn refresh_epoch(&self, id: &SourceId, worker: &LoadedSource) {
        let next = self.cache_generation(id);
        let _ = self.registry.pin().update(id.clone(), |loaded| {
            if loaded.source.same_worker(&worker.source) && next > loaded.epoch {
                LoadedSource {
                    epoch: next,
                    ..loaded.clone()
                }
            } else {
                loaded.clone()
            }
        });
        if next != worker.epoch {
            self.metadata
                .details
                .invalidate(|(comic, epoch)| &comic.source_id == id && *epoch != next);
            self.metadata
                .pages
                .invalidate(|(comic, _, epoch)| &comic.source_id == id && *epoch != next);
        }
    }

    pub fn settings(&self, id: &SourceId) -> Result<HashMap<String, Value>> {
        let schema = self.source(id)?.settings_schema();
        let stored = self.db.load_all_settings(&id.0)?;
        schema
            .into_iter()
            .map(|spec| {
                let value = match stored.get(&spec.key) {
                    Some(raw) => serde_json::from_str(raw)?,
                    None => spec.default_value,
                };
                Ok((spec.key, value))
            })
            .collect()
    }

    pub fn set(&self, id: &SourceId, key: &str, value: Option<&Value>) -> Result<()> {
        let loaded = self.source_and_epoch(id)?;
        let apply = || {
            if let Some(value) = value {
                loaded.store.save_setting(&id.0, key, value)?;
            } else {
                self.runtime
                    .block_on(loaded.source.run_setting_callback(key))?;
                self.db.bump_cache_generation(&id.0)?;
            }
            Ok(())
        };
        let result = apply();
        // A callback may have saved settings before it threw.
        self.refresh_epoch(id, &loaded);
        result
    }

    fn apply_login(
        &self,
        id: &SourceId,
        login: impl FnOnce(&VeneraSource) -> Result<()>,
    ) -> Result<AccountStatus> {
        let loaded = self.source_and_epoch(id)?;
        let result =
            login(&loaded.source).and_then(|()| Ok(self.db.bump_cache_generation(&id.0)?));
        self.refresh_epoch(id, &loaded);
        result?;
        Ok(self.account_status_from_db(id, loaded.source.account_spec().has_password_login))
    }

    pub fn login(&self, id: &SourceId, account: &str, password: &str) -> Result<AccountStatus> {
        self.apply_login(id, |source| {
            self.runtime.block_on(source.login(account, password))?;
            Ok(())
        })
    }

    pub fn login_with_cookies(&self, id: &SourceId, values: Vec<String>) -> Result<AccountStatus> {
        self.apply_login(id, |source| {
            self.runtime.block_on(source.login_with_cookies(values))?;
            Ok(())
        })
    }

    pub fn logout(&self, id: &SourceId) -> Result<(AccountStatus, Option<String>)> {
        let loaded = self.source_and_epoch(id);
        let (remote_err, cookies) = match &loaded {
            Ok(LoadedSource { source, .. }) => {
                let result = self.runtime.block_on(source.logout());
                (
                    result.err().map(|error| error.to_string()),
                    source.clear_cookies(),
                )
            }
            Err(error) => (Some(error.to_string()), Ok(())),
        };
        let auth = self.db.clear_source_auth(&id.0);
        if let Ok(worker) = loaded {
            self.refresh_epoch(id, &worker);
        }
        if let Err(error) = cookies {
            return match auth {
                Ok(()) => Err(anyhow::anyhow!(
                    "清除 Cookie 时出错，已清除本地登录态。{error}"
                )),
                Err(auth) => Err(anyhow::anyhow!(
                    "无法清除 Cookie（{error}）和本地登录态（{auth}）。"
                )),
            };
        }
        auth.context("无法清除本地登录态。")?;
        Ok((AccountStatus::default(), remote_err))
    }

    pub fn set_local_favorite(&self, mut summary: ComicSummary, add: bool, now: i64) -> Result<()> {
        let id = &summary.id.source_id;
        ensure!(
            uses_local_favorites(&self.source(id)?.descriptor()),
            "此漫画源不使用本地收藏。"
        );
        if add {
            ensure!(Self::valid_summary(&summary, id), "收藏漫画来源无效。");
            summary.cover = summary.cover.filter(reusable_location);
            self.db.add_favorite_comic(&koma_core::FavoriteComic {
                summary,
                added_at_unix: now,
                group_name: None,
            })?;
        } else {
            self.db.remove_favorite_comic(&summary.id)?;
        }
        Ok(())
    }

    pub fn add_favorite_folder(&self, id: &SourceId, name: &str) -> Result<()> {
        Ok(self
            .runtime
            .block_on(self.source(id)?.add_favorite_folder(name))?)
    }

    pub fn delete_favorite_folder(&self, id: &SourceId, folder_id: &str) -> Result<()> {
        Ok(self
            .runtime
            .block_on(self.source(id)?.delete_favorite_folder(folder_id))?)
    }

    pub fn favorite_folders(
        &self,
        id: &SourceId,
        comic_id: Option<&str>,
    ) -> Result<FavoriteFoldersResult> {
        Ok(self
            .runtime
            .block_on(self.source(id)?.load_favorite_folders(comic_id))?)
    }

    pub fn favorite_comics(
        &self,
        id: &SourceId,
        folder_id: Option<&str>,
        page: u32,
        cursor: Option<String>,
    ) -> Result<SourcePageResult<ComicSummary>> {
        let result = self.runtime.block_on(
            self.source(id)?
                .load_favorite_comics(folder_id, page, cursor),
        )?;
        ensure!(
            result.items.iter().all(|c| Self::valid_summary(c, id)),
            "收藏漫画来源无效。"
        );
        Ok(result)
    }

    pub fn add_or_del_favorite(
        &self,
        id: &SourceId,
        comic_raw_id: &str,
        folder_id: Option<&str>,
        is_adding: bool,
    ) -> Result<()> {
        self.runtime.block_on(self.source(id)?.add_or_del_favorite(
            comic_raw_id,
            folder_id,
            is_adding,
        ))?;
        self.metadata
            .details
            .invalidate(|(comic, _)| &comic.source_id == id && comic.raw_id == comic_raw_id);
        Ok(())
    }

    pub fn valid_summary(summary: &koma_core::ComicSummary, id: &SourceId) -> bool {
        &summary.id.source_id == id && summary.cover.as_ref().is_none_or(|cover| {
            matches!(cover, PageLocation::RemoteUrl { source_id, .. } if source_id == id)
        })
    }

    pub fn invalidate_comic_metadata(&self, id: &ComicId) {
        self.metadata.details.invalidate(|(comic, _)| comic == id);
        self.metadata.pages.invalidate(|(comic, _, _)| comic == id);
    }

    pub fn detail(&self, id: &ComicId) -> Result<ComicDetail> {
        self.detail_with_refresh(id, false)
    }

    pub fn detail_with_refresh(&self, id: &ComicId, force_refresh: bool) -> Result<ComicDetail> {
        let LoadedSource { source, epoch, .. } = self.source_and_epoch(&id.source_id)?;
        self.runtime.block_on(self.metadata.details.load(
            (id.clone(), epoch),
            force_refresh,
            async {
                let detail = source.load_comic_detail(&id.raw_id).await?;
                ensure!(
                    &detail.summary.id == id && Self::valid_summary(&detail.summary, &id.source_id),
                    "漫画标识与请求不符。"
                );
                Ok(detail)
            },
            metadata::reusable_detail,
        ))
    }

    pub async fn load_chapter_pages(
        &self,
        id: &ComicId,
        chapter: &ChapterId,
    ) -> Result<Vec<PageRef>> {
        self.load_chapter_pages_with_refresh(id, chapter, false)
            .await
    }

    pub async fn load_chapter_pages_with_refresh(
        &self,
        id: &ComicId,
        chapter: &ChapterId,
        force_refresh: bool,
    ) -> Result<Vec<PageRef>> {
        let LoadedSource { source, epoch, .. } = self.source_and_epoch(&id.source_id)?;
        self.metadata
            .pages
            .load(
                (id.clone(), chapter.clone(), epoch),
                force_refresh,
                async {
                    let pages = source.load_chapter_pages(&id.raw_id, &chapter.0).await?;
                    let valid = pages.iter().all(|page| {
                        matches!(
                            &page.location,
                            PageLocation::RemoteUrl { source_id, .. } if source_id == &id.source_id
                        )
                    });
                    ensure!(valid, "章节图片来源无效。");
                    Ok(pages)
                },
                |pages| metadata::reusable(pages),
            )
            .await
    }

    pub async fn fetch_image(
        &self,
        id: &SourceId,
        url: &str,
        comic_id: Option<&str>,
        ep_id: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        let source = self.source(id).map_err(|e| e.to_string())?;
        source
            .fetch_image(url, comic_id, ep_id)
            .await
            .map_err(|e| e.to_string())
    }
}
