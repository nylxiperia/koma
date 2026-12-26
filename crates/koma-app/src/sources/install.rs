use super::{SourceInfo, SourceManager, store::SwitchableSourceStore};
use anyhow::{Context, Result, ensure};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceDescriptor, SourceId, SourceStateStore,
};
use koma_source_js::{VeneraSource, fetch_source_script, http::COOKIE_STORE_KEY};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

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
pub(super) enum Origin<'a> {
    Local,
    Confirmed(&'a SourceId, Option<&'a SourceCatalogEntry>),
    Catalog(&'a SourceCatalogEntry),
    Installed(&'a InstalledSourceRecord),
    ApprovedUpdate(&'a InstalledSourceRecord, Option<&'a SourceCatalogEntry>),
}

impl<'a> Origin<'a> {
    fn validate(
        self,
        meta: &SourceDescriptor,
        previous: Option<&InstalledSourceRecord>,
    ) -> Result<(
        Option<&'a SourceCatalogEntry>,
        Option<&'a InstalledSourceRecord>,
    )> {
        let (catalog, update) = match self {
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
        Ok((catalog, update))
    }
}

pub(super) fn script_filename(key: &str) -> Result<String> {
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
    pub(super) fn managed_path(&self, record: &InstalledSourceRecord) -> Result<PathBuf> {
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

    pub(super) fn install(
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
        let (catalog, update) = origin.validate(&meta, previous)?;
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
        let record = InstalledSourceRecord {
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
        self.commit_install(
            record,
            &script,
            &records,
            previous,
            incoming_catalog,
            update.map(|old| (old, attribution.as_deref())),
        )
    }

    fn commit_install(
        &self,
        mut record: InstalledSourceRecord,
        script: &str,
        records: &[InstalledSourceRecord],
        previous: Option<&InstalledSourceRecord>,
        incoming_catalog: Option<&str>,
        expected: Option<(&InstalledSourceRecord, Option<&str>)>,
    ) -> Result<ImportOutcome> {
        let previous_path = previous.map(|r| self.managed_path(r)).transpose()?;
        let store = Arc::new(SwitchableSourceStore::new());
        let candidate = self.runtime.block_on(VeneraSource::load_candidate(
            record.id.clone(),
            script.to_owned(),
            store.clone(),
            self.http.clone(),
        ))?;
        ensure!(
            candidate.descriptor().version == record.version,
            "启动时脚本版本已更改。"
        );

        let path = self.write_candidate(&mut record, records, script.as_bytes())?;
        if let Err(error) = self.retire_on_commit(&record.id, || {
            // Read the latest snapshot only after draining the old cookie writer.
            let live = self.store();
            let cookies = if previous.is_some() {
                live.load_data(&record.id.0, COOKIE_STORE_KEY)?
            } else {
                None
            };
            candidate.commit_candidate(cookies, || {
                store.commit_to_live(live, &record, incoming_catalog, expected)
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
}
