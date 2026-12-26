//! Synchronous entry points for background jobs. No registry lock spans a JS call.
#[cfg(windows)]
mod cred;
mod metadata;

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use koma_core::{
    ChapterId, ComicDetail, ComicId, ComicSummary, CoreResult, ExplorePageSpec,
    FavoriteFoldersResult, InstalledSourceRecord, PageLocation, PageRef, SearchOptionGroup,
    SourceAccountSpec, SourceCatalogEntry, SourceDescriptor, SourceId, SourcePageResult,
    SourceSettingSpec, SourceStateStore,
};
use koma_source_js::{HttpClient, VeneraSource, fetch_source_script, http::COOKIE_STORE_KEY};
use koma_storage::LibraryDb;
use serde_json::Value;
use tokio::runtime::Runtime;

#[derive(Clone)]
pub struct SourceManager {
    pub runtime: Arc<Runtime>,
    http: Arc<HttpClient>,
    db: Arc<LibraryDb>,
    sources_dir: PathBuf,
    source_epochs: Arc<papaya::HashMap<SourceId, i64>>,
    metadata: Arc<metadata::MetadataCache>,
    registry: Arc<papaya::HashMap<SourceId, LoadedSource>>,
}

#[derive(Clone)]
pub(crate) struct LoadedSource {
    pub source: VeneraSource,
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
}

pub enum Change {
    Import(PathBuf),
    Replace {
        source_id: SourceId,
        script: String,
        catalog: Option<Box<SourceCatalogEntry>>,
    },
    Install {
        entry: SourceCatalogEntry,
        overwrite: bool,
    },
    CheckUpdate {
        record: InstalledSourceRecord,
        catalog_urls: Vec<String>,
    },
    ConfirmUpdate {
        record: InstalledSourceRecord,
        script: String,
        catalog: Option<Box<SourceCatalogEntry>>,
    },
    Toggle(InstalledSourceRecord),
    Remove(InstalledSourceRecord),
}

pub enum ImportOutcome {
    UpToDate {
        name: String,
        version: String,
    },
    NeedsReplaceConfirmation {
        existing_name: String,
        incoming_name: String,
        incoming_version: String,
        source_id: SourceId,
        script: String,
        catalog: Option<Box<SourceCatalogEntry>>,
    },
    Loaded(InstalledSourceRecord, Box<SourceInfo>),
    Disabled(InstalledSourceRecord),
    Removed(SourceId),
}

#[derive(Clone, Copy)]
enum Origin<'a> {
    Local,
    Confirmed(&'a SourceId, Option<&'a SourceCatalogEntry>),
    Catalog(&'a SourceCatalogEntry),
    Installed(&'a InstalledSourceRecord),
    ApprovedUpdate(&'a InstalledSourceRecord, Option<&'a SourceCatalogEntry>),
}

struct SourceStore(Arc<LibraryDb>);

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
struct SwitchableSourceStore {
    phase: RwLock<StorePhase>,
}

enum StorePhase {
    Isolated(Staged),
    Live(SourceStore),
}

impl SwitchableSourceStore {
    fn new() -> Self {
        Self {
            phase: RwLock::new(StorePhase::Isolated(Staged::default())),
        }
    }

    fn commit_to_live(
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
        *phase = StorePhase::Live(store);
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
            StorePhase::Live(store) => store.save_setting(source, key, value),
        }
    }
}

fn script_filename(key: &str) -> Result<String> {
    // Use a one-to-one whitelist. Replacing punctuation with '_' could overwrite
    // another source. Windows device names are reserved even with extensions.
    let stem = key
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    ensure!(
        !key.is_empty()
            && key.len() <= 200
            && !key.eq_ignore_ascii_case(SourceId::LOCAL)
            && !key.starts_with('.')
            && !key.ends_with('.')
            && !key.contains("..")
            && key
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !["COM", "LPT"]
                .iter()
                .any(|prefix| stem
                    .strip_prefix(prefix)
                    .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))),
        "无效的漫画源标识 {key:?}"
    );
    Ok(format!("{key}.js"))
}

pub fn newer_version(candidate: &str, installed: &str) -> bool {
    fn parts(version: &str) -> (&str, Option<&str>) {
        let v = version
            .trim()
            .trim_start_matches(['v', 'V'])
            .split('+')
            .next()
            .unwrap_or_default();
        v.split_once('-')
            .map_or((v, None), |(main, pre)| (main, Some(pre)))
    }
    fn numbers(v: &str) -> Vec<u64> {
        let mut parts: Vec<_> = v.split('.').filter_map(|part| part.parse().ok()).collect();
        while parts.last() == Some(&0) {
            parts.pop();
        }
        parts
    }
    let (new, a) = parts(candidate);
    let (old, b) = parts(installed);
    numbers(new)
        .cmp(&numbers(old))
        .then_with(|| match (a, b) {
            (Some(a), Some(b)) => koma_storage::natural_cmp(a, b),
            _ => a.is_none().cmp(&b.is_none()),
        })
        .is_gt()
}

fn remove_script(path: &Path) {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        eprintln!("Cleaning up source script {}: {e}", path.display());
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".import-{}-{seq}.tmp", std::process::id()));
        match File::create_new(&temp) {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|()| fs::rename(&temp, path)) {
        if let Err(cleanup) = fs::remove_file(&temp) {
            eprintln!("Cleaning up source import: {cleanup}");
        }
        return Err(e);
    }
    Ok(())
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

    fn managed_path(&self, record: &InstalledSourceRecord) -> Result<PathBuf> {
        // Existing installs may use a different basename. Validate both the
        // trusted source ID and the stored single component before joining.
        script_filename(&record.id.0)?;
        let stem = record
            .script_file
            .strip_suffix(".js")
            .context("漫画源文件名无效")?;
        script_filename(stem)?;
        let path = self.sources_dir.join(&record.script_file);
        ensure!(
            self.sources_dir.canonicalize()? == self.sources_dir,
            "漫画源目录已更改"
        );
        match path.symlink_metadata() {
            Ok(m) => ensure!(
                m.is_file() && path.canonicalize()? == path,
                "漫画源文件路径无效"
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(path)
    }

    // Write a fresh file first. The SQLite transaction publishes its name, so
    // even a crash before commit leaves the previous record and script paired.
    fn write_candidate(
        &self,
        record: &mut InstalledSourceRecord,
        installed: &[InstalledSourceRecord],
        bytes: &[u8],
    ) -> Result<PathBuf> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        loop {
            if !installed
                .iter()
                .any(|r| r.script_file.to_uppercase() == record.script_file.to_uppercase())
            {
                let path = self.managed_path(record)?;
                match File::create_new(&path) {
                    Ok(mut file) => {
                        let written = file.write_all(bytes).and_then(|()| file.sync_all());
                        drop(file);
                        if let Err(e) = written {
                            remove_script(&path);
                            return Err(e.into());
                        }
                        return Ok(path);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            record.script_file = format!("source-{}-{seq}.js", std::process::id());
        }
    }

    pub fn is_source_rate_limited(&self, id: &SourceId) -> bool {
        self.source(id).is_ok_and(|source| source.is_rate_limited())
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

    fn publish(&self, source: VeneraSource) -> SourceInfo {
        let descriptor = source.descriptor();
        let account = source.account_spec();
        let account_status =
            self.account_status_from_db(&descriptor.id, account.has_password_login);
        let info = SourceInfo {
            descriptor,
            settings: source.settings_schema(),
            pages: source.explore_pages(),
            search: source.search_options(),
            account,
            account_status,
        };
        let epoch = self.cache_generation(&info.descriptor.id);
        let previous = self
            .registry
            .pin()
            .insert(info.descriptor.id.clone(), LoadedSource { source, epoch })
            .cloned();
        if let Some(previous) = previous {
            previous.source.detach_cookies();
        }
        info
    }

    fn account_status_from_db(&self, id: &SourceId, has_password_login: bool) -> AccountStatus {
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

    fn unload(&self, id: &SourceId) {
        let previous = self.registry.pin().remove(id).cloned();
        if let Some(previous) = previous {
            previous.source.detach_cookies();
        }
    }

    fn retire_on_commit(&self, id: &SourceId, commit: impl FnOnce() -> Result<()>) -> Result<()> {
        let current = self.registry.pin().get(id).cloned();
        if let Some(loaded) = current {
            loaded.source.retire_on_commit(commit)?;
            let _ = self
                .registry
                .pin()
                .remove_if(id, |_, entry| entry.source.same_worker(&loaded.source));
            drop(loaded);
            Ok(())
        } else {
            commit()
        }
    }

    fn start(&self, id: &SourceId, script: String) -> Result<VeneraSource> {
        Ok(self.runtime.block_on(VeneraSource::load_from_script(
            id.clone(),
            script,
            Arc::new(self.store()),
            self.http.clone(),
        ))?)
    }

    fn read(&self, record: &InstalledSourceRecord) -> Result<VeneraSource> {
        let script = fs::read_to_string(self.managed_path(record)?)?;
        self.start(&record.id, script)
    }

    pub fn restore(&self, record: &InstalledSourceRecord) -> Result<SourceInfo> {
        Ok(self.publish(self.read(record)?))
    }

    pub fn catalog(&self, url: &str) -> Result<Vec<SourceCatalogEntry>> {
        Ok(self.runtime.block_on(self.http.fetch_catalog(url))?)
    }

    // The shell serializes mutations while allowing independent source restores.
    pub fn change(
        &self,
        change: Change,
        now: i64,
        pending: &HashSet<SourceId>,
    ) -> Result<ImportOutcome> {
        match change {
            Change::Import(path) => {
                ensure!(
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("js")),
                    "请选择 .js 漫画源文件。"
                );
                self.install(
                    fs::read_to_string(path)?,
                    Origin::Local,
                    false,
                    now,
                    pending,
                )
            }
            Change::Replace {
                source_id,
                script,
                catalog,
            } => self.install(
                script,
                Origin::Confirmed(&source_id, catalog.as_deref()),
                true,
                now,
                pending,
            ),
            Change::Install { entry, overwrite } => {
                let script = self
                    .runtime
                    .block_on(fetch_source_script(&self.http, &entry.download_url))?;
                self.install(script, Origin::Catalog(&entry), overwrite, now, pending)
            }
            Change::ConfirmUpdate {
                record,
                script,
                catalog,
            } => self.install(
                script,
                Origin::ApprovedUpdate(&record, catalog.as_deref()),
                true,
                now,
                pending,
            ),
            Change::CheckUpdate {
                record,
                catalog_urls,
            } => {
                ensure!(
                    self.installed()?.contains(&record),
                    "已安装的漫画源已更改，请重试。"
                );
                let entry = catalog_urls.iter().find_map(|url| {
                    self.catalog(url)
                        .ok()?
                        .into_iter()
                        .find(|entry| entry.key == record.id.0)
                });
                let (url, origin) = if let Some(entry) = &entry {
                    (entry.download_url.as_str(), Origin::Catalog(entry))
                } else {
                    let url = record
                        .source_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|url| !url.is_empty())
                        .context("该漫画源没有更新地址。")?;
                    (url, Origin::Installed(&record))
                };
                let script = self
                    .runtime
                    .block_on(fetch_source_script(&self.http, url))?;
                self.install(script, origin, true, now, pending)
            }
            Change::Toggle(mut record) => {
                record.enabled = !record.enabled;
                if record.enabled {
                    let source = self.read(&record)?;
                    ensure!(
                        self.db
                            .set_installed_source_enabled(&record.id.0, record.enabled)?,
                        "漫画源已移除。"
                    );
                    Ok(ImportOutcome::Loaded(
                        record,
                        Box::new(self.publish(source)),
                    ))
                } else {
                    ensure!(
                        self.db
                            .set_installed_source_enabled(&record.id.0, record.enabled)?,
                        "漫画源已移除。"
                    );
                    self.unload(&record.id);
                    Ok(ImportOutcome::Disabled(record))
                }
            }
            Change::Remove(record) => {
                let path = self.managed_path(&record)?;
                let old = path.try_exists()?.then(|| fs::read(&path)).transpose()?;
                if old.is_some() {
                    fs::remove_file(&path)?;
                }
                if let Err(e) = self.retire_on_commit(&record.id, || {
                    self.db.remove_installed_source(&record.id.0)?;
                    Ok(())
                }) {
                    if let Some(bytes) = old {
                        atomic_write(&path, &bytes)?;
                    }
                    return Err(e);
                }
                Ok(ImportOutcome::Removed(record.id))
            }
        }
    }

    fn install(
        &self,
        script: String,
        origin: Origin<'_>,
        overwrite: bool,
        now: i64,
        pending: &HashSet<SourceId>,
    ) -> Result<ImportOutcome> {
        let meta = self
            .runtime
            .block_on(VeneraSource::inspect_script_metadata(script.clone()))?;
        let script_file = script_filename(&meta.id.0)?;
        let records = self.installed()?;
        let previous = records.iter().find(|r| r.id == meta.id);
        let (catalog, update) = match origin {
            Origin::Local => (None, None),
            Origin::Installed(record) => (None, Some(record)),
            Origin::ApprovedUpdate(record, catalog) => (catalog, Some(record)),
            Origin::Confirmed(id, catalog) => {
                ensure!(
                    id == &meta.id && previous.is_some(),
                    "待替换的漫画源已更改。"
                );
                (catalog, None)
            }
            Origin::Catalog(entry) => (Some(entry), None),
        };
        if let Some(record) = update {
            ensure!(record.id == meta.id, "脚本标识与已安装的漫画源不符。");
            ensure!(previous == Some(record), "已安装的漫画源已更改，请重试。");
        }
        if let Some(entry) = catalog {
            ensure!(entry.key == meta.id.0, "脚本标识与仓库记录不符。");
            ensure!(
                koma_core::AppConfig::catalog_url(&entry.catalog_url).is_some(),
                "仓库地址无效。"
            );
        }
        let approved = matches!(origin, Origin::Confirmed(..) | Origin::ApprovedUpdate(..));
        if catalog.is_some() || update.is_some() {
            ensure!(!meta.version.trim().is_empty(), "脚本缺少版本号。");
            if let Some(installed) = previous
                && !newer_version(&meta.version, &installed.version)
            {
                ensure!(overwrite && !approved, "脚本版本未更新。");
                return Ok(ImportOutcome::UpToDate {
                    name: installed.name.clone(),
                    version: installed.version.clone(),
                });
            }
        }
        let attribution = self.db.source_catalog(&meta.id.0)?;
        let verified = attribution.as_deref().filter(|index| {
            update
                .and_then(|r| r.source_url.as_deref())
                .is_some_and(|url| koma_source_js::catalog::matches_catalog_origin(index, url))
        });
        let incoming_catalog = catalog.map(|entry| entry.catalog_url.as_str()).or(verified);
        if let Some(existing) = previous
            && !approved
            && (incoming_catalog.is_none() || incoming_catalog != attribution.as_deref())
        {
            return Ok(ImportOutcome::NeedsReplaceConfirmation {
                existing_name: existing.name.clone(),
                incoming_name: meta.name,
                incoming_version: meta.version,
                source_id: meta.id,
                script,
                catalog: catalog.cloned().map(Box::new),
            });
        }
        ensure!(
            overwrite == previous.is_some(),
            "已安装的漫画源已更改，请重试。"
        );
        ensure!(
            !pending.contains(&meta.id),
            "该漫画源正在启动，请稍后重试。"
        );
        // A confirmed mirror change replaces both URLs. Legacy updates keep their script URL.
        let source_url = catalog
            .map(|entry| entry.download_url.clone())
            .or_else(|| update.and_then(|r| r.source_url.clone()));
        let mut record = InstalledSourceRecord {
            script_file,
            id: meta.id,
            name: meta.name,
            version: meta.version,
            source_url,
            enabled: previous.is_none_or(|r| r.enabled),
            added_at_unix: previous.map_or(now, |r| r.added_at_unix),
            sort_order: match previous {
                Some(r) => r.sort_order,
                None => records
                    .last()
                    .map_or(-1, |r| r.sort_order)
                    .checked_add(1)
                    .context("漫画源排序序号已达上限。")?,
            },
        };
        let previous_path = previous.map(|r| self.managed_path(r)).transpose()?;
        let store = Arc::new(SwitchableSourceStore::new());
        let candidate = self.runtime.block_on(VeneraSource::load_candidate(
            record.id.clone(),
            script.clone(),
            store.clone(),
            self.http.clone(),
        ))?;
        ensure!(
            candidate.descriptor().version == record.version,
            "启动时脚本版本已更改。"
        );

        let path = self.write_candidate(&mut record, &records, script.as_bytes())?;
        if let Err(error) = self.retire_on_commit(&record.id, || {
            // Read the latest snapshot only after draining the old cookie writer.
            let live = self.store();
            let cookies = if overwrite {
                live.load_data(&record.id.0, COOKIE_STORE_KEY)?
            } else {
                None
            };
            candidate.commit_candidate(cookies, || {
                store.commit_to_live(
                    live,
                    &record,
                    incoming_catalog,
                    update.map(|old| (old, attribution.as_deref())),
                )
            })
        }) {
            remove_script(&path);
            return Err(error);
        }
        if let Some(path) = previous_path {
            remove_script(&path);
        }
        if record.enabled {
            Ok(ImportOutcome::Loaded(
                record,
                Box::new(self.publish(candidate)),
            ))
        } else {
            candidate.detach_cookies();
            Ok(ImportOutcome::Disabled(record))
        }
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
    fn refresh_epoch(&self, id: &SourceId, previous: i64) {
        let next = self.cache_generation(id);
        let _ = self.registry.pin().update(id.clone(), |loaded| {
            if loaded.epoch == previous {
                LoadedSource {
                    source: loaded.source.clone(),
                    epoch: next,
                }
            } else {
                loaded.clone()
            }
        });
    }

    pub fn settings(&self, id: &SourceId) -> Result<HashMap<String, Value>> {
        self.source(id)?
            .settings_schema()
            .into_iter()
            .map(|spec| {
                let value = self
                    .db
                    .load_setting(&id.0, &spec.key)?
                    .unwrap_or(spec.default_value);
                Ok((spec.key, value))
            })
            .collect()
    }

    pub fn set(&self, id: &SourceId, key: &str, value: Option<&Value>) -> Result<()> {
        let loaded = self.source_and_epoch(id)?;
        let apply = || {
            if let Some(value) = value {
                self.store().save_setting(&id.0, key, value)?;
            } else {
                self.runtime
                    .block_on(loaded.source.run_setting_callback(key))?;
                self.db.bump_cache_generation(&id.0)?;
            }
            Ok(())
        };
        let result = apply();
        // A callback may have saved settings before it threw.
        self.refresh_epoch(id, loaded.epoch);
        result
    }

    pub fn login(&self, id: &SourceId, account: &str, password: &str) -> Result<AccountStatus> {
        let LoadedSource { source, epoch } = self.source_and_epoch(id)?;
        let spec = source.account_spec();
        self.runtime.block_on(source.login(account, password))?;
        self.db.bump_cache_generation(&id.0)?;
        self.refresh_epoch(id, epoch);
        Ok(self.account_status_from_db(id, spec.has_password_login))
    }

    pub fn login_with_cookies(&self, id: &SourceId, values: Vec<String>) -> Result<AccountStatus> {
        let LoadedSource { source, epoch } = self.source_and_epoch(id)?;
        let spec = source.account_spec();
        self.runtime.block_on(source.login_with_cookies(values))?;
        self.db.bump_cache_generation(&id.0)?;
        self.refresh_epoch(id, epoch);
        Ok(self.account_status_from_db(id, spec.has_password_login))
    }

    pub fn logout(&self, id: &SourceId) -> Result<(AccountStatus, Option<String>)> {
        let loaded = self.source_and_epoch(id);
        let epoch = loaded.as_ref().ok().map(|loaded| loaded.epoch);
        let (remote_err, cookies) = match loaded {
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
        if let Some(epoch) = epoch {
            self.refresh_epoch(id, epoch);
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
        let LoadedSource { source, epoch } = self.source_and_epoch(&id.source_id)?;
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
        let LoadedSource { source, epoch } = self.source_and_epoch(&id.source_id)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = r#"class Demo extends ComicSource {
        key="demo"
        name="Demo"
        version="2"
        settings={
            base:{type:"input",default:"default"},
            reset:{type:"callback",callback:()=>this.saveSetting("base","reset")}
        }
        comic={
            loadInfo:id=>({title:this.loadSetting("base"),cover:"https://demo/shared",chapters:{One:{ep:"Chapter"}}}),
            loadEp:(id,ep)=>({images:["https://demo/shared"]}),
            onThumbnailLoad:url=>({url:"https://demo/cover"}),
            onImageLoad:(url,id,ep)=>{
                if(url!=="https://demo/shared" || id!=="book" || ep!=="ep") throw "bad context";
                return {url:"https://demo/page",onResponse:bytes=>new Uint8Array(bytes).reverse()};
            }
        }
    }"#;

    async fn serve(listener: tokio::net::TcpListener) -> io::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let upgrade = SCRIPT.replace(r#"version="2""#, r#"version="3""#);
        let alien = SCRIPT.replace(r#"key="demo""#, r#"key="other""#);
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut request = String::new();
            BufReader::new(&mut socket).read_line(&mut request).await?;
            let body = match request.split_whitespace().nth(1) {
                Some("/custom/index.json") => {
                    r#"[{"name":"Demo","key":"demo","version":"2","fileName":"demo.js"}]"#
                }
                Some("/mirror/index.json") => {
                    r#"[{"name":"Demo","key":"demo","version":"2","fileName":"upgrade.js"}]"#
                }
                Some("/other/index.json") => {
                    r#"[{"name":"Other","key":"other","version":"3","fileName":"other.js"}]"#
                }
                Some("/custom/demo.js") => SCRIPT,
                Some("/custom/upgrade.js" | "/mirror/upgrade.js") => &upgrade,
                Some("/custom/alien.js") => &alien,
                Some("/page") => "abc",
                Some("/cover") => "cover",
                _ => {
                    socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await?;
                    continue;
                }
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
        }
    }

    fn check_update(record: &InstalledSourceRecord, catalogs: &[&str]) -> Change {
        Change::CheckUpdate {
            record: record.clone(),
            catalog_urls: catalogs.iter().map(|url| (*url).to_owned()).collect(),
        }
    }

    #[test]
    fn check_update_prefers_configured_mirror_and_falls_back_without_a_match() -> Result<()> {
        with_installed(|manager, mut record, _| {
            let mut manager = manager.clone();
            let listener = manager
                .runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
            manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
            let server = manager.runtime.spawn(serve(listener));
            let pending = HashSet::new();
            let dead = "https://demo/old/index.json";
            let other = "https://demo/other/index.json";
            let mirror = "https://demo/mirror/index.json";
            let current = "https://demo/custom/index.json";
            record.source_url = Some("https://demo/old/demo.js".into());
            manager.db.commit_source_install(
                &record,
                Some(dead),
                &HashMap::new(),
                &HashMap::new(),
            )?;

            assert!(matches!(
                manager.change(check_update(&record, &[current, mirror]), 2, &pending)?,
                ImportOutcome::UpToDate { .. }
            ));
            // The mirror index still says v2, but its script already contains v3.
            let ImportOutcome::NeedsReplaceConfirmation {
                script, catalog, ..
            } = manager.change(
                check_update(&record, &[dead, other, mirror, current]),
                2,
                &pending,
            )?
            else {
                anyhow::bail!("expected mirror migration prompt");
            };
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(dead));
            manager.change(
                Change::ConfirmUpdate {
                    record,
                    script,
                    catalog,
                },
                3,
                &pending,
            )?;
            let updated = manager.installed()?.remove(0);
            assert_eq!(updated.version, "3");
            assert_eq!(
                updated.source_url.as_deref(),
                Some("https://demo/mirror/upgrade.js")
            );
            assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(mirror));
            assert!(matches!(
                manager.change(check_update(&updated, &[dead, other]), 4, &pending)?,
                ImportOutcome::UpToDate { version, .. } if version == "3"
            ));
            server.abort();
            Ok(())
        })
    }

    #[test]
    fn check_update_is_read_only_until_a_newer_matching_script_arrives() -> Result<()> {
        with_installed(|manager, mut record, _| {
            let mut manager = manager.clone();
            let listener = manager
                .runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
            manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
            let server = manager.runtime.spawn(serve(listener));
            let pending = HashSet::new();
            assert!(
                manager
                    .change(check_update(&record, &[]), 2, &pending)
                    .is_err()
            );
            let entry = catalog_entry("2");
            record.source_url = Some("https://demo/custom/demo.js".into());
            manager.db.upsert_installed_source(&record)?;
            let epoch = manager.cache_generation(&record.id);
            let path = manager.managed_path(&record)?;
            for change in [
                Change::Install {
                    entry: SourceCatalogEntry {
                        download_url: "https://demo/custom/demo.js".into(),
                        ..entry
                    },
                    overwrite: true,
                },
                check_update(&record, &[]),
            ] {
                assert!(
                    matches!(manager.change(change, 2, &pending)?, ImportOutcome::UpToDate {name, version}
                        if name == "Demo" && version == "2")
                );
                assert_eq!(manager.installed()?, std::slice::from_ref(&record));
                assert_eq!(manager.cache_generation(&record.id), epoch);
                assert_eq!(fs::read_to_string(&path)?, SCRIPT);
            }
            manager
                .store()
                .save_data("demo", "token", &Value::from("session"))?;
            record.source_url = Some("https://demo/custom/alien.js".into());
            manager.db.upsert_installed_source(&record)?;
            assert!(
                manager
                    .change(check_update(&record, &[]), 3, &pending)
                    .is_err()
            );
            assert_eq!(manager.cache_generation(&record.id), epoch);
            record.source_url = Some("https://demo/custom/upgrade.js".into());
            manager.db.upsert_installed_source(&record)?;
            manager.change(Change::Toggle(record), 3, &pending)?;
            let record = manager.installed()?.remove(0);
            let url = record.source_url.clone();
            let ImportOutcome::NeedsReplaceConfirmation {
                script, catalog, ..
            } = manager.change(check_update(&record, &[]), 3, &pending)?
            else {
                anyhow::bail!("legacy update must prompt");
            };
            assert!(catalog.is_none());
            assert_eq!(script, SCRIPT.replace(r#"version="2""#, r#"version="3""#));
            assert_eq!(manager.installed()?, std::slice::from_ref(&record));
            assert_eq!(manager.cache_generation(&record.id), epoch);
            assert_eq!(fs::read_to_string(&path)?, SCRIPT);
            server.abort();
            assert!(matches!(
                manager.change(
                    Change::ConfirmUpdate {
                        record,
                        script,
                        catalog
                    },
                    3,
                    &pending
                )?,
                ImportOutcome::Disabled(_)
            ));
            let updated = manager.installed()?.remove(0);
            assert_eq!(updated.version, "3");
            assert_eq!(updated.source_url, url);
            assert!(!updated.enabled);
            assert_eq!(manager.db.source_catalog("demo")?, None);
            assert_eq!(
                manager.store().load_data("demo", "token")?,
                Some(Value::from("session"))
            );
            Ok(())
        })
    }

    #[test]
    fn direct_updates_require_current_record_and_matching_catalog_origin() -> Result<()> {
        with_installed(|manager, mut record, _| {
            let mut manager = manager.clone();
            let listener = manager
                .runtime
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
            manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
            record.source_url = Some("https://demo/custom/upgrade.js".into());
            let check = || manager.change(check_update(&record, &[]), 2, &HashSet::new());
            // No server is accepting requests yet. Reject the stale URL before fetching.
            let error = check().err().context("stale update accepted")?;
            assert!(error.to_string().contains("已更改"));
            let server = manager.runtime.spawn(serve(listener));
            for index in [
                "https://demo/other/index.json",
                "https://demo/custom/index.json",
            ] {
                manager.db.commit_source_install(
                    &record,
                    Some(index),
                    &HashMap::new(),
                    &HashMap::new(),
                )?;
                if index.contains("/other/") {
                    assert!(matches!(
                        check()?,
                        ImportOutcome::NeedsReplaceConfirmation { .. }
                    ));
                    assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
                } else {
                    assert!(matches!(check()?, ImportOutcome::Loaded(..)));
                    assert_eq!(manager.source(&record.id)?.descriptor().version, "3");
                    assert_eq!(manager.db.source_catalog("demo")?.as_deref(), Some(index));
                    assert!(
                        manager
                            .db
                            .commit_source_install_checked(
                                &record,
                                Some(index),
                                &HashMap::new(),
                                &HashMap::new(),
                                Some((&record, Some(index)))
                            )
                            .is_err()
                    );
                    assert_eq!(manager.installed()?[0].version, "3");
                }
            }
            server.abort();
            Ok(())
        })
    }

    #[test]
    fn import_catalog_update_restore_image_hooks_and_removal() -> Result<()> {
        use crate::media::MediaWindow;
        let root = std::env::temp_dir().join(format!("koma-manager-{}", std::process::id()));
        fs::create_dir(&root)?;
        let db = LibraryDb::open(root.join("db"), root.join("gallery"))?;
        let dir = root.join("sources");
        let mut manager = SourceManager::new(db.clone(), &dir)?;
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.http = Arc::new(HttpClient::for_loopback(listener.local_addr()?)?);
        let server = manager.runtime.spawn(serve(listener));
        let original = root.join("original.js");
        fs::write(&original, SCRIPT.replace("version=\"2\"", "version=\"1\""))?;
        let pending = HashSet::new();
        manager.change(Change::Import(original.clone()), 1, &pending)?;
        let id = SourceId("demo".into());
        assert_eq!(manager.settings(&id)?["base"], "default");
        manager.set(&id, "base", Some(&Value::from("edited")))?;
        let catalog_url = "https://demo/custom/index.json";
        let custom = manager.catalog(catalog_url)?;
        assert_eq!(custom[0].download_url, "https://demo/custom/demo.js");
        let entry = custom.into_iter().next().context("catalog entry")?;
        let mut wrong = entry.clone();
        wrong.key = "other".into();
        assert!(
            manager
                .change(
                    Change::Install {
                        entry: wrong,
                        overwrite: true
                    },
                    2,
                    &pending
                )
                .is_err()
        );
        assert_eq!(manager.installed()?[0].version, "1");
        let prompt = manager.change(
            Change::Install {
                entry,
                overwrite: true,
            },
            2,
            &pending,
        )?;
        assert_eq!(manager.installed()?[0].version, "1");
        confirm_catalog(&manager, prompt)?;
        assert_eq!(
            manager.db.source_catalog("demo")?.as_deref(),
            Some(catalog_url)
        );
        let record = manager.installed()?.pop().context("installed source")?;
        assert_eq!(record.version, "2");
        let installed_path = dir.join(&record.script_file);
        assert_eq!(fs::read_to_string(&installed_path)?, SCRIPT);
        assert!(!dir.join("demo.js").exists());
        let comic = ComicId {
            source_id: id.clone(),
            raw_id: "book".into(),
        };
        let detail = manager.detail(&comic)?;
        assert_eq!(detail.summary.title, "edited");
        let chapter = &detail.chapters[0].id;
        let pages = manager
            .runtime
            .block_on(manager.load_chapter_pages(&comic, chapter))?;
        let reader = MediaWindow::new(16, Some(manager.clone()), None).page_reader();
        let url = &pages[0].location;
        assert_eq!(detail.summary.cover.as_ref(), Some(url));
        assert_eq!(
            reader.cover_bytes(url).map_err(anyhow::Error::msg)?,
            b"cover"
        );
        let bytes = reader
            .read_page_bytes_any(url, Some((&comic, chapter)))
            .map_err(anyhow::Error::msg)?;
        assert_eq!(bytes, b"cba");
        assert!(reader.read_page_bytes_any(url, None).is_err());
        manager.set(&id, "reset", None)?;
        assert_eq!(manager.settings(&id)?["base"], "reset");
        manager.change(Change::Toggle(record.clone()), 3, &pending)?;
        assert!(manager.source(&id).is_err());
        let disabled = manager.installed()?.pop().context("disabled")?;
        assert!(!disabled.enabled);
        manager.change(Change::Toggle(disabled), 4, &pending)?;
        manager.unload(&id);
        manager.restore(&record)?;
        assert_eq!(manager.detail(&comic)?.summary.title, "reset");
        manager.change(Change::Remove(record), 5, &pending)?;
        assert_eq!(manager.installed()?, []);
        assert!(!installed_path.exists());
        assert!(original.exists());
        assert!(reader.cover_bytes(url).is_err());
        server.abort();
        drop((reader, manager, db));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn with_installed(
        test: impl FnOnce(&SourceManager, InstalledSourceRecord, &Path) -> Result<()>,
    ) -> Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "koma-install-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let db = LibraryDb::open(root.join("db"), root.join("gallery"))?;
        let manager = SourceManager::new(db, &root.join("sources"))?;
        let path = root.join("import.js");
        fs::write(&path, SCRIPT)?;
        manager.change(Change::Import(path.clone()), 1, &HashSet::new())?;
        let record = manager.installed()?.pop().context("initial install")?;
        let result = test(&manager, record, &path);
        drop(manager);
        fs::remove_dir_all(root)?;
        result
    }

    #[test]
    fn failed_callback_still_publishes_the_saved_setting_epoch() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = &record.id;
            let script = SCRIPT.replace(
                r#"()=>this.saveSetting("base","reset")"#,
                r#"()=>{this.saveSetting("base","changed");throw "after save"}"#,
            );
            manager.change(
                Change::Replace {
                    source_id: id.clone(),
                    script,
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            let before = manager.source_and_epoch(id)?.epoch;
            let error = manager
                .set(id, "reset", None)
                .err()
                .context("expected callback error")?;
            assert!(error.to_string().contains("after save"));
            assert_eq!(manager.settings(id)?["base"], "changed");
            assert!(manager.cache_generation(id) > before);
            assert_eq!(
                manager.source_and_epoch(id)?.epoch,
                manager.cache_generation(id)
            );
            Ok(())
        })
    }

    #[test]
    fn replacement_merges_init_cookies_with_authenticated_session_across_restart() -> Result<()> {
        with_installed(|manager, record, _| {
            let script = r#"class Session extends ComicSource {
                key="demo"
                name="Demo"
                version="1"
                url="https://example.org/"
                account={login:()=>Network.setCookies(this.url, [
                    {name:"TSID",value:"session"}, {name:"pref",value:"0"}
                ])}
                async init() { INIT }
                settings={check:{callback:async()=>{
                    const values = (await Network.getCookies(this.url)).map(c=>c.name+"="+c.value);
                    this.saveData("live", values.sort().join(";"));
                }}}
            }"#;
            let replace = |script| {
                manager.change(
                    Change::Replace {
                        source_id: record.id.clone(),
                        script,
                        catalog: None,
                    },
                    2,
                    &HashSet::new(),
                )
            };
            replace(script.replace("INIT", ""))?;
            manager.login(&record.id, "alice", "password")?;
            replace(script.replace(r#"version="1""#, r#"version="2""#).replace(
                "INIT",
                r#"Network.setCookies(this.url,[{name:"pref",value:"1"}]);"#,
            ))?;
            let check = || -> Result<()> {
                manager
                    .runtime
                    .block_on(manager.source(&record.id)?.run_setting_callback("check"))?;
                assert_eq!(
                    manager.store().load_data("demo", "live")?,
                    Some("TSID=session;pref=1".into())
                );
                Ok(())
            };
            check()?;
            let snapshot = manager
                .store()
                .load_data("demo", COOKIE_STORE_KEY)?
                .context("cookies")?;
            assert_eq!(snapshot.as_array().map(Vec::len), Some(2));
            manager.unload(&record.id);
            manager.restore(&manager.installed()?.remove(0))?;
            check()
        })
    }

    #[test]
    fn replacement_inherits_only_untouched_cookies_and_retires_old_writers() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = &record.id;
            let replace = |version, init: &str| -> Result<()> {
                let script = r#"class Session extends ComicSource {
                    key="demo"
                    name="Session"
                    version="VERSION"
                    url="https://example.org/"
                    set(value) { Network.setCookies(this.url, [{name:"session",value}]); }
                    async read() { return (await Network.getCookies(this.url))[0]?.value ?? "empty"; }
                    async init(){ this.saveData("at_init", await this.read()); INIT }
                    account={login:()=>this.set("authenticated")}
                    settings={
                        stale:{callback:()=>this.set("stale")},
                        check:{callback:async()=>this.saveData("live", await this.read())}
                    }
                }"#.replace("VERSION", version).replace("INIT", init);
                manager.change(
                    Change::Replace {
                        source_id: id.clone(),
                        script,
                        catalog: None,
                    },
                    2,
                    &HashSet::new(),
                )?;
                Ok(())
            };
            let check = |expected: &str| -> Result<()> {
                manager
                    .runtime
                    .block_on(manager.source(id)?.run_setting_callback("check"))?;
                assert_eq!(
                    manager.store().load_data("demo", "live")?,
                    Some(expected.into())
                );
                Ok(())
            };
            replace("3", "")?;
            let original = manager.source(id)?;
            assert!(
                manager
                    .retire_on_commit(id, || anyhow::bail!("rollback"))
                    .is_err()
            );
            manager.login(id, "alice", "secret")?;
            assert!(manager.db.load_data("demo", COOKIE_STORE_KEY)?.is_some());
            replace("4", "")?;
            assert_eq!(
                manager.store().load_data("demo", "at_init")?,
                Some("empty".into())
            );
            check("authenticated")?;
            manager
                .runtime
                .block_on(original.run_setting_callback("stale"))?;
            manager.unload(id);
            manager.restore(&manager.installed()?.pop().context("replacement")?)?;
            check("authenticated")?;
            let old = manager.source(id)?;
            replace("5", r#"this.set("replacement");"#)?;
            manager
                .runtime
                .block_on(old.run_setting_callback("stale"))?;
            check("replacement")?;
            let saved = manager
                .store()
                .load_data("demo", COOKIE_STORE_KEY)?
                .context("snapshot")?;
            assert_eq!(saved[0]["value"], "replacement");
            replace("6", "Network.deleteCookies(this.url);")?;
            check("empty")?;
            assert_eq!(manager.db.load_data("demo", COOKIE_STORE_KEY)?, None);
            Ok(())
        })
    }

    #[test]
    fn cookie_credentials_survive_restart_and_are_removed_on_logout_and_uninstall() -> Result<()> {
        with_installed(|manager, record, _| {
            let script = r#"class Session extends ComicSource {
                key="demo"
                name="Session"
                version="3"
                url="https://a.example.org/"
                async init() {
                    this.saveData("restored", (await Network.getCookies("https://b.example.org/")).length);
                }
                settings={late:{callback:()=>Network.setCookies(this.url,[{name:"late",value:"1"}])}}
                account={login:()=>Network.setCookies(this.url,[
                    new Cookie({name:"TSID",value:"private-session",domain:".example.org"})
                ])}
            }"#;
            let id = &record.id;
            manager.change(
                Change::Replace {
                    source_id: id.clone(),
                    script: script.into(),
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            let updated = manager.installed()?.pop().context("session source")?;
            manager.login(id, "alice", "password")?;
            let key = "__koma_cookies";
            let raw = manager
                .db
                .load_data("demo", key)?
                .context("cookie snapshot")?;
            #[cfg(windows)]
            assert!(cred::wrapped(&raw) && !raw.to_string().contains("private-session"));
            assert!(raw.is_object() || raw.is_array());
            manager.unload(id);
            manager.restore(&updated)?;
            assert_eq!(
                manager.store().load_data("demo", "restored")?,
                Some(1.into())
            );
            manager.logout(id)?;
            assert_eq!(manager.db.load_data("demo", key)?, None);
            manager.login(id, "alice", "password")?;
            let retired = manager.source(id)?;
            manager.change(Change::Remove(updated), 3, &HashSet::new())?;
            manager
                .runtime
                .block_on(retired.run_setting_callback("late"))?;
            assert_eq!(manager.db.load_data("demo", key)?, None);
            Ok(())
        })
    }

    #[test]
    fn signed_covers_and_empty_chapter_results_are_refetched() -> Result<()> {
        with_installed(|manager, record, _| {
            let script = r#"class Transient extends ComicSource {
                key="demo"
                name="Transient"
                version="3"
                details=0
                pages=0
                comic={
                    loadInfo:cover=>({title:String(++this.details),cover}),
                    loadEp:()=>({images:++this.pages===1 ? [] : ["https://example.org/page"]})
                }
            }"#;
            manager.change(
                Change::Replace {
                    source_id: record.id.clone(),
                    script: script.into(),
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            let comic = |cover: &str| ComicId {
                source_id: record.id.clone(),
                raw_id: cover.into(),
            };
            for url in [
                "komiic-ticket:abc",
                "https://example.org/cover?expiresAt=1700000000",
                "https://example.org/cover?sig=a&exp=1700000000",
                "https://example.org/cover?Expires=1700000000",
                "https://example.org/cover?arg=expires%3D1700000000",
            ] {
                let id = comic(url);
                assert_ne!(
                    manager.detail(&id)?.summary.title,
                    manager.detail(&id)?.summary.title
                );
            }
            let id = comic("https://example.org/cover");
            assert_eq!(manager.detail(&id)?, manager.detail(&id)?);
            let pages = || {
                manager
                    .runtime
                    .block_on(manager.load_chapter_pages(&id, &ChapterId("ep".into())))
            };
            assert_eq!(pages()?.len(), 0);
            assert_eq!(pages()?.len(), 1);
            Ok(())
        })
    }

    #[test]
    fn metadata_refresh_epochs_tickets_and_favorites() -> Result<()> {
        with_installed(|manager, record, _| {
            let script = r#"class Cache extends ComicSource {
                key="demo"
                name="Cache"
                version="3"
                details=0
                pages=0
                favorites={addOrDelFavorite:()=>{}}
                comic={
                    loadInfo:()=>({title:String(++this.details)}),
                    loadEp:(_,ep)=>({images:[ep+String(++this.pages)]})
                }
            }"#;
            let id = ComicId {
                source_id: record.id.clone(),
                raw_id: "book".into(),
            };
            manager.change(
                Change::Replace {
                    source_id: record.id.clone(),
                    script: script.into(),
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            let pages = |prefix: &str, force| {
                manager
                    .runtime
                    .block_on(manager.load_chapter_pages_with_refresh(
                        &id,
                        &ChapterId(prefix.into()),
                        force,
                    ))
            };
            let prefix = "https://demo/";
            assert_eq!(manager.detail(&id)?.summary.title, "1");
            assert_eq!(manager.clone().detail(&id)?.summary.title, "1");
            let original = pages(prefix, false)?;
            assert_eq!(original, pages(prefix, false)?);
            let forced = pages(prefix, true)?;
            assert_ne!(original, forced);
            manager.invalidate_comic_metadata(&id);
            assert_eq!(manager.detail_with_refresh(&id, true)?.summary.title, "2");
            let refreshed = pages(prefix, false)?;
            assert_ne!(refreshed, forced);
            for ticket in ["komiic-ticket:abc", "https://demo/?expiresAt="] {
                assert_ne!(pages(ticket, false)?, pages(ticket, false)?);
            }
            manager.add_or_del_favorite(&record.id, "book", None, true)?;
            assert_eq!(manager.detail(&id)?.summary.title, "3");
            assert_eq!(pages(prefix, false)?, refreshed);
            manager.set(&record.id, "mode", Some(&true.into()))?;
            assert_eq!(manager.detail(&id)?.summary.title, "4");
            assert_ne!(pages(prefix, false)?, refreshed);
            Ok(())
        })
    }

    #[test]
    fn source_credentials_round_trip_through_store_and_account_status() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = &record.id;
            let store = manager.store();
            for (key, value, secret) in [
                (
                    "account",
                    serde_json::json!(["读者", "secret-password"]),
                    "secret-password",
                ),
                ("token", Value::from("demo-token"), "demo-token"),
            ] {
                store.save_data(&id.0, key, &value)?;
                let raw = manager
                    .db
                    .load_data(&id.0, key)?
                    .context("stored credential")?;
                if cfg!(windows) {
                    let payload = raw["__koma_dpapi_v1"].as_str().context("DPAPI wrapper")?;
                    assert_ne!(payload, "");
                    assert!(!raw.to_string().contains(secret));
                } else {
                    assert_eq!(raw, value);
                }
                assert_eq!(store.load_data(&id.0, key)?, Some(value));
                #[cfg(windows)]
                assert!(
                    manager
                        .db
                        .load_data(&id.0, key)?
                        .is_some_and(|raw| cred::wrapped(&raw))
                );
                let status = manager.account_status_from_db(id, true);
                assert!(status.logged_in);
                assert_eq!(
                    status.username.as_deref(),
                    (key == "account").then_some("读者")
                );
                store.delete_data(&id.0, key)?;
            }
            Ok(())
        })
    }

    #[test]
    fn legacy_plaintext_credentials_remain_readable() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = &record.id;
            let store = manager.store();
            for (key, value) in [
                ("account", serde_json::json!(["legacy", "password"])),
                ("token", Value::from("old-token")),
            ] {
                manager.db.save_data(&id.0, key, &value)?;
                assert_eq!(store.load_data(&id.0, key)?, Some(value));
                #[cfg(windows)]
                assert!(
                    manager
                        .db
                        .load_data(&id.0, key)?
                        .is_some_and(|raw| cred::wrapped(&raw))
                );
                let status = manager.account_status_from_db(id, true);
                assert!(status.logged_in);
                assert_eq!(
                    status.username.as_deref(),
                    (key == "account").then_some("legacy")
                );
                store.delete_data(&id.0, key)?;
            }
            Ok(())
        })
    }

    #[cfg(windows)]
    #[test]
    fn custom_keys_migrate_and_unreadable_dpapi_data_is_missing() -> Result<()> {
        with_installed(|manager, record, _| {
            let store = manager.store();
            for key in ["refresh_token", "cookies", "session", "custom"] {
                manager.db.save_data("demo", key, &Value::from("legacy"))?;
                assert_eq!(store.load_data("demo", key)?, Some(Value::from("legacy")));
                assert!(
                    manager
                        .db
                        .load_data("demo", key)?
                        .is_some_and(|v| cred::wrapped(&v))
                );
            }
            manager.db.save_data(
                "demo",
                "token",
                &serde_json::json!({"__koma_dpapi_v1":"AQID"}),
            )?;
            assert_eq!(store.load_data("demo", "token")?, None);
            assert!(!manager.restore(&record)?.account_status.logged_in);
            store.save_data("demo", "token", &Value::from("fresh"))?;
            assert_eq!(
                store.load_data("demo", "token")?,
                Some(Value::from("fresh"))
            );
            Ok(())
        })
    }

    #[test]
    fn catalog_changes_require_confirmation_and_preserve_original_until_commit() -> Result<()> {
        with_installed(|manager, record, _| {
            let entry = catalog_entry("3");
            let update = |entry: &SourceCatalogEntry, version: &str| {
                manager.install(
                    SCRIPT.replace("version=\"2\"", &format!("version=\"{version}\"")),
                    Origin::Catalog(entry),
                    true,
                    2,
                    &HashSet::new(),
                )
            };
            let old = manager.source_and_epoch(&record.id)?;
            let initial = manager.cache_generation(&record.id);
            confirm_catalog(manager, update(&entry, "3")?)?;
            assert_eq!(old.epoch, initial);
            assert_eq!(old.source.descriptor().version, "2");
            let new = manager.source_and_epoch(&record.id)?;
            assert!(new.epoch > initial);
            assert_eq!(new.source.descriptor().version, "3");
            assert!(matches!(update(&entry, "4")?, ImportOutcome::Loaded(..)));
            let mut other = entry.clone();
            other.catalog_url = "https://demo/other/index.json".into();
            let prompt = update(&other, "5")?;
            assert_eq!(manager.installed()?[0].version, "4");
            assert_eq!(manager.db.source_catalog("demo")?, Some(entry.catalog_url));
            confirm_catalog(manager, prompt)?;
            assert_eq!(manager.db.source_catalog("demo")?, Some(other.catalog_url));
            Ok(())
        })
    }

    #[test]
    fn new_sources_append_and_replacements_keep_their_position() -> Result<()> {
        with_installed(|manager, first, path| {
            let pending = HashSet::new();
            fs::write(path, SCRIPT.replace("key=\"demo\"", "key=\"second\""))?;
            manager.change(Change::Import(path.into()), 2, &pending)?;
            let second = SourceId("second".into());
            let order = [second.clone(), first.id.clone()];
            let rows = manager.installed()?;
            assert_eq!(rows[0], first);
            assert_eq!(rows[1].id, second);
            assert_eq!(rows[1].sort_order, 1);
            let sorted = manager.reorder(&order)?;
            assert_eq!(sorted[0].id, second);
            manager.change(
                Change::Replace {
                    catalog: None,
                    source_id: first.id.clone(),
                    script: SCRIPT.into(),
                },
                3,
                &pending,
            )?;
            let rows = manager.installed()?;
            assert_eq!(rows[1].id, first.id);
            assert_eq!(rows[1].sort_order, 1);
            manager.change(Change::Toggle(rows[1].clone()), 4, &pending)?;
            assert!(!manager.installed()?[1].enabled);
            Ok(())
        })
    }

    fn confirm_catalog(manager: &SourceManager, prompt: ImportOutcome) -> Result<ImportOutcome> {
        let ImportOutcome::NeedsReplaceConfirmation {
            source_id,
            script,
            catalog,
            ..
        } = prompt
        else {
            anyhow::bail!("missing catalog replacement prompt");
        };
        ensure!(catalog.is_some());
        manager.change(
            Change::Replace {
                source_id,
                script,
                catalog,
            },
            3,
            &HashSet::new(),
        )
    }

    fn catalog_entry(version: &str) -> SourceCatalogEntry {
        SourceCatalogEntry {
            key: "demo".into(),
            version: version.into(),
            name: "Demo".into(),
            file_name: "demo.js".into(),
            description: None,
            download_url: "https://demo/demo.js".into(),
            catalog_url: "https://demo/index.json".into(),
        }
    }

    #[test]
    fn local_conflict_requires_confirmation_before_startup() -> Result<()> {
        with_installed(|manager, record, path| {
            let incoming = r#"class NewSource extends ComicSource {
                key="demo"
                name="Incoming"
                version="3"
                init(){ throw new Error("incoming init ran"); }
            }"#;
            fs::write(path, incoming)?;
            let outcome = manager.change(Change::Import(path.to_owned()), 2, &HashSet::new())?;
            let ImportOutcome::NeedsReplaceConfirmation {
                existing_name,
                incoming_name,
                incoming_version,
                source_id,
                script,
                catalog,
            } = outcome
            else {
                anyhow::bail!("missing replacement prompt")
            };
            assert_eq!(existing_name, record.name);
            assert_eq!(incoming_name, "Incoming");
            assert_eq!(incoming_version, "3");
            assert_eq!(source_id, record.id);
            assert_eq!(script, incoming);
            assert_eq!(manager.source(&record.id)?.descriptor().name, "Demo");
            assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
            assert_eq!(manager.installed()?, [record]);
            // Even if the file changes, only the inspected bytes may run.
            fs::write(path, SCRIPT)?;
            let err = manager
                .change(
                    Change::Replace {
                        source_id,
                        script,
                        catalog,
                    },
                    3,
                    &HashSet::new(),
                )
                .err()
                .context("confirmed candidate should fail in init")?;
            assert!(err.to_string().contains("incoming init ran"), "{err}");
            Ok(())
        })
    }

    #[test]
    fn failed_init_discards_settings_writes_and_deletions() -> Result<()> {
        with_installed(|manager, record, _| {
            let db = &manager.db;
            db.save_setting("demo", "base", &Value::from("original"))?;
            db.save_data("demo", "account", &Value::from("old"))?;
            db.save_data("demo", "token", &Value::from("secret"))?;
            let script = r#"class Candidate extends ComicSource {
                key="demo"
                name="New"
                version="3"
                init() {
                    if (this.loadSetting("base") === "original" || this.loadData("token") != null ||
                        this.loadData("account") != null) throw "leaked live state";
                    this.saveSetting("base", "replaced");
                    this.saveData("account", "new");
                    this.saveData("extra", true);
                    this.deleteData("token");
                    if (this.loadSetting("base") !== "replaced" ||
                        this.loadData("account") !== "new" || this.loadData("token") != null)
                        throw "bad overlay";
                    throw new Error("after writes");
                }
            }"#;
            let error = manager
                .change(
                    Change::Replace {
                        catalog: None,
                        source_id: record.id.clone(),
                        script: script.into(),
                    },
                    2,
                    &HashSet::new(),
                )
                .err()
                .context("failed init accepted")?;
            assert!(error.to_string().contains("after writes"), "{error}");
            assert_eq!(
                db.load_setting("demo", "base")?,
                Some(Value::from("original"))
            );
            assert_eq!(db.load_data("demo", "account")?, Some(Value::from("old")));
            assert_eq!(db.load_data("demo", "token")?, Some(Value::from("secret")));
            assert_eq!(db.load_data("demo", "extra")?, None);
            assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
            assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
            assert_eq!(manager.installed()?, [record]);
            Ok(())
        })
    }

    #[test]
    fn confirmed_install_commits_init_once_then_writes_live() -> Result<()> {
        with_installed(|manager, record, _| {
            manager.db.save_data("demo", "token", &Value::from("old"))?;
            let script = SCRIPT.replace(
                "class Demo extends ComicSource {",
                r#"class Demo extends ComicSource {
                init() {
                    this.saveData("starts", (this.loadData("starts") ?? 0) + 1);
                    this.saveSetting("base", "ready");
                    this.deleteData("token");
                }"#,
            );
            manager.change(
                Change::Replace {
                    catalog: None,
                    source_id: record.id.clone(),
                    script,
                },
                2,
                &HashSet::new(),
            )?;
            assert_eq!(
                manager.store().load_data("demo", "starts")?,
                Some(Value::from(1))
            );
            assert_eq!(manager.db.load_data("demo", "token")?, None);
            assert_eq!(manager.settings(&record.id)?["base"], "ready");
            manager.set(&record.id, "reset", None)?;
            assert_eq!(manager.settings(&record.id)?["base"], "reset");
            Ok(())
        })
    }

    #[test]
    fn disabled_catalog_update_stays_disabled() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = record.id.clone();
            manager.change(Change::Toggle(record), 2, &HashSet::new())?;
            let script = SCRIPT.replace("version=\"2\"", "version=\"3\"");
            let result = manager.install(
                script.clone(),
                Origin::Catalog(&catalog_entry("3")),
                true,
                3,
                &HashSet::new(),
            )?;
            assert!(matches!(
                confirm_catalog(manager, result)?,
                ImportOutcome::Disabled(_)
            ));
            let updated = manager.installed()?.pop().context("updated record")?;
            assert!(!updated.enabled);
            assert_eq!(updated.version, "3");
            assert_eq!(fs::read_to_string(manager.managed_path(&updated)?)?, script);
            assert!(manager.source(&id).is_err());
            Ok(())
        })
    }

    #[test]
    fn catalog_allows_lagging_index_version_and_rejects_downgrades() -> Result<()> {
        with_installed(|manager, record, _| {
            for (advertised, actual) in [("3", "1"), ("2", "2"), ("1", "1"), ("3", " ")] {
                let script = SCRIPT.replace("version=\"2\"", &format!("version=\"{actual}\""));
                let outcome = manager.install(
                    script,
                    Origin::Catalog(&catalog_entry(advertised)),
                    true,
                    2,
                    &HashSet::new(),
                );
                if actual.trim().is_empty() {
                    assert!(outcome.is_err());
                } else {
                    assert!(matches!(outcome?, ImportOutcome::UpToDate { .. }));
                }
                assert_eq!(manager.installed()?, std::slice::from_ref(&record));
                assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
                assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
            }
            // Upstream index.json may lag behind the script's own newer version (e.g. manwaba 1.0.2 vs 1.0.3).
            let newer = SCRIPT.replace("version=\"2\"", "version=\"3\"");
            let prompt = manager.install(
                newer.clone(),
                Origin::Catalog(&catalog_entry("2.5")),
                true,
                3,
                &HashSet::new(),
            )?;
            confirm_catalog(manager, prompt)?;
            let updated = manager.installed()?.pop().context("updated")?;
            assert_eq!(updated.version, "3");
            assert_eq!(fs::read_to_string(manager.managed_path(&updated)?)?, newer);
            Ok(())
        })
    }

    #[test]
    fn expired_startup_cookies_retire_authenticated_images() -> Result<()> {
        with_installed(|manager, record, _| {
            let script = SCRIPT.replace(
                "class Demo extends ComicSource {",
                r#"class Demo extends ComicSource {
                account = { loginWithCookies: { fields: ["session"], validate: () => false } }
            "#,
            );
            fs::write(manager.managed_path(&record)?, script)?;
            manager
                .store()
                .save_data("demo", "account", &serde_json::json!(["expired"]))?;
            manager
                .store()
                .save_data("demo", "token", &Value::from("old"))?;
            let before = manager.cache_generation(&record.id);
            assert!(!manager.restore(&record)?.account_status.logged_in);
            assert!(manager.source_and_epoch(&record.id)?.epoch > before);
            Ok(())
        })
    }

    #[test]
    fn remote_logout_failure_still_clears_local_credentials_and_changes_epoch() -> Result<()> {
        with_installed(|manager, record, _| {
            let id = record.id;
            let store = manager.store();
            let script = SCRIPT.replace(
                "class Demo extends ComicSource {",
                r#"class Demo extends ComicSource {
                account = {
                    login: () => { this.saveData("refresh_token", "secret"); },
                    logout: () => { throw "remote unavailable"; }
                }"#,
            );
            manager.change(
                Change::Replace {
                    source_id: id.clone(),
                    script,
                    catalog: None,
                },
                2,
                &HashSet::new(),
            )?;
            let before = manager.cache_generation(&id);
            manager.login(&id, "alice", "password")?;
            let login = manager.cache_generation(&id);
            assert!(login > before);
            assert!(store.load_data("demo", "refresh_token")?.is_some());
            store.save_data("demo", "session", &Value::from("private"))?;
            store.save_data("demo", "unrelated", &Value::from(true))?;
            let (status, remote_error) = manager.logout(&id)?;
            assert!(!status.logged_in);
            assert!(remote_error.is_some());
            assert!(manager.cache_generation(&id) > login);
            for key in ["account", "refresh_token", "session"] {
                assert_eq!(manager.db.load_data("demo", key)?, None);
            }
            assert_eq!(
                store.load_data("demo", "unrelated")?,
                Some(Value::from(true))
            );
            Ok(())
        })
    }

    #[test]
    fn account_login_relogin_and_remote_favorites_sync() -> Result<()> {
        with_installed(|manager, _, _| {
            let script = r#"class SyncSource extends ComicSource {
                key = "sync"
                name = "Sync"
                version = "1.0.0"
                account = {
                    login: async (user, pwd) => {
                        if (user !== "alice" || pwd !== "secret") throw "bad credentials";
                        this.saveData("token", "fresh-token");
                        return "ok";
                    },
                    logout: () => {
                        this.deleteData("token");
                    }
                }
                favorites = {
                    multiFolder: true,
                    addFolder: async (name) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        this.saveData("folder", name);
                    },
                    deleteFolder: async (id) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        if (id !== "f3" || this.loadData("folder") !== "新建") throw "wrong folder";
                        this.deleteData("folder");
                    },
                    loadFolders: async (comicId) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        return {
                            folders: { f1: "默认收藏", f2: "待看" },
                            favorited: comicId === "c1" ? ["f1"] : []
                        };
                    },
                    loadComics: async (page, folder) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        const list = this.loadData("favs_" + folder) ?? [];
                        return { comics: list, maxPage: 1 };
                    },
                    addOrDelFavorite: async (comicId, folderId, isAdding) => {
                        if (this.loadData("token") === "expired") throw "Login expired";
                        const key = "favs_" + folderId;
                        let list = this.loadData(key) ?? [];
                        if (isAdding) list.push({ id: comicId, title: "Title " + comicId, subTitle: "Author" });
                        else list = list.filter(c => c.id !== comicId);
                        this.saveData(key, list);
                        return "ok";
                    }
                }
                comic = {
                    loadInfo: async (id) => ({
                        title: "Title " + id,
                        tags: { "作者": ["むちまろ"] },
                        chapters: { One: { ep1: "第1话" } }
                    }),
                    loadEp: async () => ({ images: [] })
                }
            }"#;
            let ImportOutcome::Loaded(_, info) =
                manager.install(script.into(), Origin::Local, false, 1, &HashSet::new())?
            else {
                anyhow::bail!("missing sync source");
            };
            let id = SourceId("sync".into());
            assert!(info.descriptor.capabilities.account_login);
            assert!(info.descriptor.capabilities.favorites);
            assert!(info.descriptor.capabilities.favorites_multi_folder);
            assert!(!info.account_status.logged_in);

            let detail = manager.detail(&ComicId {
                source_id: id.clone(),
                raw_id: "c1".into(),
            })?;
            assert_eq!(detail.summary.subtitle.as_deref(), Some("むちまろ"));

            let status = manager.login(&id, "alice", "secret")?;
            assert!(status.logged_in);
            assert_eq!(status.username.as_deref(), Some("alice"));

            assert!(info.descriptor.capabilities.favorites_can_add_folder);
            assert!(info.descriptor.capabilities.favorites_can_delete_folder);
            manager
                .store()
                .save_data("sync", "token", &Value::from("expired"))?;
            manager.add_favorite_folder(&id, "新建")?;
            manager
                .store()
                .save_data("sync", "token", &Value::from("expired"))?;
            manager.delete_favorite_folder(&id, "f3")?;
            assert!(manager.store().load_data("sync", "folder")?.is_none());
            manager.add_or_del_favorite(&id, "c1", Some("f1"), true)?;
            // Simulate token expiry and confirm automatic re-login retries transparently.
            manager
                .db
                .save_data("sync", "token", &Value::from("expired"))?;
            let folders = manager.favorite_folders(&id, Some("c1"))?;
            assert_eq!(folders.folders.len(), 2);
            assert_eq!(folders.favorited, vec!["f1"]);

            let page = manager.favorite_comics(&id, Some("f1"), 1, None)?;
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].subtitle.as_deref(), Some("Author"));

            let (status, remote_err) = manager.logout(&id)?;
            assert_eq!(remote_err, None);
            assert!(!status.logged_in);
            assert_eq!(status.username, None);
            Ok(())
        })
    }

    #[test]
    fn managed_scripts_are_single_safe_windows_filenames() -> Result<()> {
        assert_eq!(script_filename("copy_Manga-2.0")?, "copy_Manga-2.0.js");
        for key in [
            "", " ", "local", "LOCAL", "..", "../x", r"a\b", "C:foo", "a%2fb", "x:ads", "con",
            "aux.txt", "LPT1", "a.", "a?", "x\0",
        ] {
            assert!(script_filename(key).is_err(), "{key:?}");
        }
        Ok(())
    }

    #[test]
    fn compares_versions_numerically() {
        assert!(newer_version("v1.10.0", "1.9.2"));
        assert!(!newer_version("1.2", "1.2.0"));
        assert!(!newer_version("1.0", "2.0"));
        assert!(newer_version("1.2", "1.2-rc.1"));
        assert!(!newer_version("1.2.0+other", "1.2"));
    }
}
