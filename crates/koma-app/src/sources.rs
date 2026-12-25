//! Synchronous entry points for background jobs. No registry lock spans a JS call.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use koma_core::{
    ChapterId, ComicDetail, ComicId, CoreResult, ExplorePageSpec, InstalledSourceRecord, PageRef,
    SearchOptionGroup, SourceCatalogEntry, SourceDescriptor, SourceId, SourceSettingSpec,
    SourceStateStore,
};
use koma_source_js::{HttpClient, VeneraSource, fetch_source_script, fetch_venera_catalog};
use koma_storage::LibraryDb;
use serde_json::Value;
use tokio::runtime::Runtime;

#[derive(Clone)]
pub struct SourceManager {
    pub runtime: Arc<Runtime>,
    http: Arc<HttpClient>,
    db: Arc<LibraryDb>,
    sources_dir: PathBuf,
    registry: Arc<Mutex<HashMap<SourceId, VeneraSource>>>,
}

pub struct SourceInfo {
    pub descriptor: SourceDescriptor,
    pub settings: Vec<SourceSettingSpec>,
    pub pages: Vec<ExplorePageSpec>,
    pub search: Vec<SearchOptionGroup>,
}

pub enum Change {
    Import(PathBuf),
    Replace {
        source_id: SourceId,
        script: String,
    },
    Install {
        entry: SourceCatalogEntry,
        overwrite: bool,
    },
    Toggle(InstalledSourceRecord),
    Remove(InstalledSourceRecord),
}

pub enum ImportOutcome {
    NeedsReplaceConfirmation {
        existing_name: String,
        incoming_name: String,
        incoming_version: String,
        source_id: SourceId,
        script: String,
    },
    Loaded(InstalledSourceRecord, SourceInfo),
    Disabled(InstalledSourceRecord),
    Removed(SourceId),
}

#[derive(Clone, Copy)]
enum Origin<'a> {
    Local,
    Confirmed(&'a SourceId),
    Catalog(&'a SourceCatalogEntry),
}

const COPY_MANGA: &str = "copy_manga";
const DEVICE_KEYS: [&str; 3] = ["_deviceinfo", "_device", "_pseudoid"];

fn clear_device_data(id: &SourceId, store: &dyn SourceStateStore) -> CoreResult<()> {
    if id.0 == COPY_MANGA {
        for key in DEVICE_KEYS {
            store.delete_data(COPY_MANGA, key)?;
        }
    }
    Ok(())
}

fn visible_settings(source: &VeneraSource) -> Vec<SourceSettingSpec> {
    let mut settings = source.settings_schema();
    if source.descriptor().id.0 == COPY_MANGA {
        settings.retain(|s| {
            !matches!(
                s.key.as_str(),
                "clear_device_info" | "auto_clear_device_info"
            )
        });
    }
    settings
}

struct SourceStore(Arc<dyn SourceStateStore>);

impl SourceStateStore for SourceStore {
    fn load_data(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        // Concurrent header builders must never see another request's device.
        if source == COPY_MANGA && DEVICE_KEYS.contains(&key) {
            return Ok(None);
        }
        self.0.load_data(source, key)
    }

    fn save_data(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        if source == COPY_MANGA && DEVICE_KEYS.contains(&key) {
            return Ok(());
        }
        self.0.save_data(source, key, value)
    }

    fn delete_data(&self, source: &str, key: &str) -> CoreResult<()> {
        self.0.delete_data(source, key)
    }

    fn load_setting(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        if source == COPY_MANGA && key == "auto_clear_device_info" {
            return Ok(Some(Value::Bool(true)));
        }
        self.0.load_setting(source, key)
    }

    fn save_setting(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.0.save_setting(source, key, value)
    }
}

#[derive(Default)]
struct Staged {
    // A tombstone hides the live value until the transaction commits.
    data: HashMap<String, Option<Value>>,
    settings: HashMap<String, Value>,
}

// The JS bridge binds each worker to one trusted source key. Keep its store
// alive across publication so init runs once, including any timers it started.
struct SwitchableSourceStore {
    live: Arc<LibraryDb>,
    staged: RwLock<Option<Staged>>,
}

impl SwitchableSourceStore {
    fn new(live: Arc<LibraryDb>) -> Self {
        Self {
            live,
            staged: RwLock::new(Some(Staged::default())),
        }
    }

    fn commit_to_live(&self, record: &InstalledSourceRecord) -> Result<()> {
        let mut phase = self
            .staged
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let staged = phase.as_ref().context("漫画源已提交。")?;
        self.live
            .commit_source_install(record, &staged.data, &staged.settings)?;
        *phase = None;
        Ok(())
    }

    fn write_data(&self, source: &str, key: &str, value: Option<&Value>) -> CoreResult<()> {
        let mut phase = self
            .staged
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(staged) = phase.as_mut() {
            staged.data.insert(key.to_owned(), value.cloned());
            Ok(())
        } else if let Some(value) = value {
            self.live.save_data(source, key, value)
        } else {
            self.live.delete_data(source, key)
        }
    }
}

impl SourceStateStore for SwitchableSourceStore {
    fn load_data(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        let phase = self
            .staged
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = phase.as_ref().and_then(|s| s.data.get(key)) {
            return Ok(value.clone());
        }
        self.live.load_data(source, key)
    }

    fn save_data(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        self.write_data(source, key, Some(value))
    }

    fn delete_data(&self, source: &str, key: &str) -> CoreResult<()> {
        self.write_data(source, key, None)
    }

    fn load_setting(&self, source: &str, key: &str) -> CoreResult<Option<Value>> {
        let phase = self
            .staged
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = phase.as_ref().and_then(|s| s.settings.get(key)) {
            return Ok(Some(value.clone()));
        }
        self.live.load_setting(source, key)
    }

    fn save_setting(&self, source: &str, key: &str, value: &Value) -> CoreResult<()> {
        let mut phase = self
            .staged
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(staged) = phase.as_mut() {
            staged.settings.insert(key.to_owned(), value.clone());
            Ok(())
        } else {
            self.live.save_setting(source, key, value)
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
            db: Arc::new(db),
            sources_dir: sources_dir.canonicalize()?,
            registry: Arc::default(),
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

    pub fn source(&self, id: &SourceId) -> Result<VeneraSource> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
            .with_context(|| format!("漫画源「{}」未安装、未启用或尚未加载。", id.0))
    }

    fn publish(&self, source: VeneraSource) -> SourceInfo {
        let info = SourceInfo {
            descriptor: source.descriptor(),
            settings: visible_settings(&source),
            pages: source.explore_pages(),
            search: source.search_options(),
        };
        let previous = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(info.descriptor.id.clone(), source);
        drop(previous);
        info
    }

    fn unload(&self, id: &SourceId) {
        let previous = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        drop(previous);
    }

    fn start(&self, id: &SourceId, script: String) -> Result<VeneraSource> {
        clear_device_data(id, self.db.as_ref())?;
        Ok(self.runtime.block_on(VeneraSource::load_from_script(
            id.clone(),
            script,
            Arc::new(SourceStore(self.db.clone())),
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

    pub fn catalog(&self) -> Result<Vec<SourceCatalogEntry>> {
        Ok(self.runtime.block_on(fetch_venera_catalog(&self.http))?)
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
            Change::Replace { source_id, script } => {
                self.install(script, Origin::Confirmed(&source_id), true, now, pending)
            }
            Change::Install { entry, overwrite } => {
                let script = self
                    .runtime
                    .block_on(fetch_source_script(&self.http, &entry.download_url))?;
                self.install(script, Origin::Catalog(&entry), overwrite, now, pending)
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
                    Ok(ImportOutcome::Loaded(record, self.publish(source)))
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
                if let Err(e) = self.db.remove_installed_source(&record.id.0) {
                    if let Some(bytes) = old {
                        atomic_write(&path, &bytes)?;
                    }
                    return Err(e.into());
                }
                self.unload(&record.id);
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
        let source_url = match origin {
            Origin::Local => {
                if let Some(existing) = previous {
                    return Ok(ImportOutcome::NeedsReplaceConfirmation {
                        existing_name: existing.name.clone(),
                        incoming_name: meta.name,
                        incoming_version: meta.version,
                        source_id: meta.id,
                        script,
                    });
                }
                None
            }
            Origin::Confirmed(id) => {
                ensure!(
                    id == &meta.id && previous.is_some(),
                    "待替换的漫画源已更改。"
                );
                None
            }
            Origin::Catalog(entry) => {
                ensure!(entry.key == meta.id.0, "脚本标识与仓库记录不符。");
                ensure!(entry.version == meta.version, "脚本版本与仓库记录不符。");
                if let Some(installed) = previous {
                    ensure!(
                        newer_version(&meta.version, &installed.version),
                        "脚本版本未更新。"
                    );
                }
                Some(entry.download_url.clone())
            }
        };
        ensure!(
            overwrite == previous.is_some(),
            "已安装的漫画源已更改，请重试。"
        );
        ensure!(
            !pending.contains(&meta.id),
            "该漫画源正在启动，请稍后重试。"
        );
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
        let store = Arc::new(SwitchableSourceStore::new(self.db.clone()));
        // Stage deletions too, so a rejected candidate cannot alter the installed source.
        clear_device_data(&record.id, store.as_ref())?;
        let candidate = self.runtime.block_on(VeneraSource::load_candidate(
            record.id.clone(),
            script.clone(),
            Arc::new(SourceStore(store.clone())),
            self.http.clone(),
        ))?;
        ensure!(
            candidate.descriptor().version == record.version,
            "启动时脚本版本已更改。"
        );

        let path = self.write_candidate(&mut record, &records, script.as_bytes())?;
        if let Err(error) = store.commit_to_live(&record) {
            remove_script(&path);
            return Err(error);
        }
        if let Some(path) = previous_path {
            remove_script(&path);
        }
        if record.enabled {
            Ok(ImportOutcome::Loaded(record, self.publish(candidate)))
        } else {
            self.unload(&record.id);
            Ok(ImportOutcome::Disabled(record))
        }
    }

    pub fn settings(&self, id: &SourceId) -> Result<HashMap<String, Value>> {
        visible_settings(&self.source(id)?)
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
        if let Some(value) = value {
            self.db.save_setting(&id.0, key, value)?;
        } else {
            self.runtime
                .block_on(self.source(id)?.run_setting_callback(key))?;
        }
        Ok(())
    }

    pub fn valid_summary(summary: &koma_core::ComicSummary, id: &SourceId) -> bool {
        &summary.id.source_id==id && summary.cover.as_ref().is_none_or(|cover|{
            matches!(cover, koma_core::PageLocation::RemoteUrl {source_id,..} if source_id==id)
        })
    }

    pub fn detail(&self, id: &ComicId) -> Result<ComicDetail> {
        let detail = self
            .runtime
            .block_on(self.source(&id.source_id)?.load_comic_detail(&id.raw_id))?;
        ensure!(
            &detail.summary.id == id && Self::valid_summary(&detail.summary, &id.source_id),
            "漫画标识与请求不符。"
        );
        Ok(detail)
    }

    pub async fn load_chapter_pages(
        &self,
        id: &ComicId,
        chapter: &ChapterId,
    ) -> Result<Vec<PageRef>> {
        let pages = self
            .source(&id.source_id)?
            .load_chapter_pages(&id.raw_id, &chapter.0)
            .await?;
        let valid=pages.iter().all(|page|{
            matches!(&page.location,koma_core::PageLocation::RemoteUrl {source_id,..} if source_id==&id.source_id)
        });
        ensure!(valid, "章节图片来源无效。");
        Ok(pages)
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
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut request = String::new();
            BufReader::new(&mut socket).read_line(&mut request).await?;
            let body = match request.split_whitespace().nth(1) {
                Some("/venera-app/venera-configs/main/index.json") => {
                    r#"[{"name":"Demo","key":"demo","version":"2","fileName":"demo.js"}]"#
                }
                Some("/venera-app/venera-configs/main/demo.js") => SCRIPT,
                Some("/page") => "abc",
                Some("/cover") => "cover",
                _ => "unexpected",
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
        }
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
        let entry = manager.catalog()?.pop().context("catalog entry")?;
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
        manager.change(
            Change::Install {
                entry,
                overwrite: true,
            },
            2,
            &pending,
        )?;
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
        let reader = MediaWindow::new(16, Some(manager.clone())).page_reader();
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

    #[test]
    fn copy_manga_device_keys_never_reach_staged_or_live_storage() -> Result<()> {
        with_installed(|manager, _, _| {
            let db = &manager.db;
            let staged = Arc::new(SwitchableSourceStore::new(db.clone()));
            for inner in [staged as Arc<dyn SourceStateStore>, db.clone()] {
                let store = SourceStore(inner.clone());
                for key in DEVICE_KEYS {
                    for value in ["first", "concurrent"] {
                        store.save_data(COPY_MANGA, key, &value.into())?;
                        assert_eq!(store.load_data(COPY_MANGA, key)?, None);
                        assert_eq!(inner.load_data(COPY_MANGA, key)?, None);
                        assert_eq!(db.load_data(COPY_MANGA, key)?, None);
                    }
                    inner.save_data(COPY_MANGA, key, &"legacy".into())?;
                    assert_eq!(store.load_data(COPY_MANGA, key)?, None);
                    store.delete_data(COPY_MANGA, key)?;
                }
                store.save_data(COPY_MANGA, "account", &true.into())?;
                assert_eq!(store.load_data(COPY_MANGA, "account")?, Some(true.into()));
            }
            Ok(())
        })
    }

    #[test]
    fn copy_manga_install_and_restore_use_fresh_devices_and_hide_controls() -> Result<()> {
        with_installed(|manager, _, _| {
            let db = &manager.db;
            let seed = || -> CoreResult<()> {
                db.save_setting(COPY_MANGA, "auto_clear_device_info", &false.into())?;
                for key in DEVICE_KEYS {
                    db.save_data(COPY_MANGA, key, &"old".into())?;
                }
                Ok(())
            };
            let check = |info: SourceInfo| -> Result<()> {
                assert_eq!(info.settings.len(), 1);
                assert_eq!(info.settings[0].key, "base");
                assert_eq!(
                    manager.settings(&info.descriptor.id)?,
                    HashMap::from([("base".into(), "ok".into())])
                );
                for key in DEVICE_KEYS {
                    assert_eq!(db.load_data(COPY_MANGA, key)?, None);
                }
                let comic = ComicId {
                    source_id: info.descriptor.id,
                    raw_id: "1".into(),
                };
                assert_eq!(manager.detail(&comic)?.summary.title, "fresh");
                Ok(())
            };
            let script = r#"class Copy extends ComicSource {
                key="copy_manga"
                name="Copy"
                version="1"
                settings={
                    auto_clear_device_info:{type:"switch",default:false},
                    clear_device_info:{type:"callback",callback:()=>{}},
                    base:{type:"input",default:"ok"}
                }
                init(){
                    if(this.loadSetting("auto_clear_device_info") !== true) throw "auto clear off";
                    for(const k of ["_deviceinfo","_device","_pseudoid"])
                        if(this.loadData(k) != null) throw "stale device";
                    if(!this.loadData("installed")) this.saveData("_device", "init");
                    this.saveData("installed", true);
                }
                comic={loadInfo:async ()=>{
                    await Promise.all([1,2,3].map(async request=>{
                        for(const k of ["_deviceinfo","_device","_pseudoid"]) {
                            if(this.loadData(k) != null) throw "shared device";
                            this.saveData(k, request);
                        }
                        await Promise.resolve();
                        for(const k of ["_deviceinfo","_device","_pseudoid"]) this.deleteData(k);
                    }));
                    return {title:this.loadSetting("auto_clear_device_info") === true ? "fresh" : "stale",
                            cover:"https://demo/shared", chapters:{One:{ep:"chapter"}}};
                }}
            }"#;
            seed()?;
            db.save_data("demo", "_device", &"other".into())?;
            let ImportOutcome::Loaded(record, info) =
                manager.install(script.into(), Origin::Local, false, 1, &HashSet::new())?
            else {
                anyhow::bail!("missing source")
            };
            check(info)?;
            manager.unload(&record.id);
            seed()?;
            check(manager.restore(&record)?)?;
            assert_eq!(db.load_data("demo", "_device")?, Some("other".into()));
            Ok(())
        })
    }

    fn catalog_entry(version: &str) -> SourceCatalogEntry {
        SourceCatalogEntry {
            key: "demo".into(),
            version: version.into(),
            name: "Demo".into(),
            file_name: "demo.js".into(),
            description: None,
            download_url: "https://demo/demo.js".into(),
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
                .change(Change::Replace { source_id, script }, 3, &HashSet::new())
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
                    if (this.loadSetting("base") !== "original") throw "bad fallback";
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
                    source_id: record.id.clone(),
                    script,
                },
                2,
                &HashSet::new(),
            )?;
            assert_eq!(
                manager.db.load_data("demo", "starts")?,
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
            assert!(matches!(result, ImportOutcome::Disabled(_)));
            let updated = manager.installed()?.pop().context("updated record")?;
            assert!(!updated.enabled);
            assert_eq!(updated.version, "3");
            assert_eq!(fs::read_to_string(manager.managed_path(&updated)?)?, script);
            assert!(manager.source(&id).is_err());
            Ok(())
        })
    }

    #[test]
    fn catalog_rejects_mismatched_equal_and_older_versions() -> Result<()> {
        with_installed(|manager, record, _| {
            for (advertised, actual) in [("4", "3"), ("3", "1"), ("2", "2"), ("1", "1")] {
                let script = SCRIPT.replace("version=\"2\"", &format!("version=\"{actual}\""));
                assert!(
                    manager
                        .install(
                            script,
                            Origin::Catalog(&catalog_entry(advertised)),
                            true,
                            2,
                            &HashSet::new()
                        )
                        .is_err()
                );
                assert_eq!(manager.installed()?, std::slice::from_ref(&record));
                assert_eq!(fs::read_to_string(manager.managed_path(&record)?)?, SCRIPT);
                assert_eq!(manager.source(&record.id)?.descriptor().version, "2");
            }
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
