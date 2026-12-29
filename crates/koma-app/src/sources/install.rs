use super::{SourceInfo, SourceManager, store::SwitchableSourceStore};
use anyhow::{Context, Result, ensure};
use koma_core::{
    InstalledSourceRecord, SourceCatalogEntry, SourceDescriptor, SourceId, SourceStateStore,
};
use koma_source_js::{VeneraSource, catalog::matches_catalog_origin, http::COOKIE_STORE_KEY};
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
        catalog: Option<Box<ConfirmationOrigin>>,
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
        catalog: Option<Box<ConfirmationOrigin>>,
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
        catalog: Option<Box<ConfirmationOrigin>>,
    },
    Loaded(InstalledSourceRecord, Box<SourceInfo>),
    Disabled(InstalledSourceRecord),
    Removed(SourceId),
}

// The existing confirmation dialog displays catalog_url. For a redirect
// outside the catalog, show the effective script URL and grant no catalog trust.
pub struct ConfirmationOrigin {
    pub catalog_url: String,
    pub download_url: String,
    from_catalog: bool,
}

impl ConfirmationOrigin {
    fn index(&self) -> Option<&str> {
        self.from_catalog.then_some(&self.catalog_url)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Origin<'a> {
    Local,
    Confirmed(&'a SourceId, Option<&'a ConfirmationOrigin>),
    Catalog(&'a SourceCatalogEntry),
    Installed(&'a InstalledSourceRecord, &'a str),
    ApprovedUpdate(&'a InstalledSourceRecord, Option<&'a ConfirmationOrigin>),
}

struct ValidatedOrigin<'a> {
    source_url: Option<&'a str>,
    catalog: Option<&'a str>,
    update: Option<&'a InstalledSourceRecord>,
}

impl<'a> Origin<'a> {
    fn validate(
        self,
        meta: &SourceDescriptor,
        previous: Option<&InstalledSourceRecord>,
        attribution: Option<&'a str>,
    ) -> Result<ValidatedOrigin<'a>> {
        let (source_url, catalog, update) = match self {
            Origin::Local => (None, None, None),
            Origin::Installed(record, url) => (Some(url), attribution, Some(record)),
            Origin::Catalog(entry) => {
                ensure!(entry.key == meta.id.0, "脚本标识与仓库记录不符。");
                ensure!(
                    koma_core::AppConfig::catalog_url(&entry.catalog_url).is_some(),
                    "仓库地址无效。"
                );
                (
                    Some(entry.download_url.as_str()),
                    Some(entry.catalog_url.as_str()),
                    None,
                )
            }
            Origin::Confirmed(id, remote) => {
                ensure!(
                    id == &meta.id && previous.is_some(),
                    "待替换的漫画源已更改。"
                );
                (
                    remote.map(|r| r.download_url.as_str()),
                    remote.and_then(ConfirmationOrigin::index),
                    None,
                )
            }
            Origin::ApprovedUpdate(record, remote) => (
                remote
                    .map(|r| r.download_url.as_str())
                    .or(record.source_url.as_deref()),
                remote.and_then(ConfirmationOrigin::index),
                Some(record),
            ),
        };
        if let Some(record) = update {
            ensure!(record.id == meta.id, "脚本标识与已安装的漫画源不符。");
            ensure!(previous == Some(record), "已安装的漫画源已更改，请重试。");
        }
        Ok(ValidatedOrigin {
            source_url,
            catalog: catalog
                .filter(|index| source_url.is_some_and(|url| matches_catalog_origin(index, url))),
            update,
        })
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

fn check_pending(id: &SourceId, pending: &HashSet<SourceId>) -> Result<()> {
    ensure!(!pending.contains(id), "该漫画源正在启动，请稍后重试。");
    Ok(())
}

impl SourceManager {
    fn download_entry(
        &self,
        mut entry: SourceCatalogEntry,
        overwrite: bool,
        now: i64,
        pending: &HashSet<SourceId>,
    ) -> Result<ImportOutcome> {
        let (script, final_url) = self
            .runtime
            .block_on(self.http.fetch_script_with_origin(&entry.download_url))?;
        entry.download_url = final_url;
        self.install(script, Origin::Catalog(&entry), overwrite, now, pending)
    }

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
                self.download_entry(entry, overwrite, now, pending)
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
                let mut failure = None;
                for url in catalog_urls {
                    match self.catalog(&url) {
                        Ok(entries) => {
                            if let Some(entry) =
                                entries.into_iter().find(|entry| entry.key == record.id.0)
                            {
                                return self.download_entry(entry, true, now, pending);
                            }
                        }
                        Err(error) => failure = Some(error),
                    }
                }
                let url = record
                    .source_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| {
                        failure.unwrap_or_else(|| anyhow::anyhow!("该漫画源没有更新地址。"))
                    })?;
                let (script, final_url) = self
                    .runtime
                    .block_on(self.http.fetch_script_with_origin(url))?;
                self.install(
                    script,
                    Origin::Installed(&record, &final_url),
                    true,
                    now,
                    pending,
                )
            }
            Change::Toggle(mut record) => {
                check_pending(&record.id, pending)?;
                if record.enabled {
                    let mut starting = self.starting();
                    self.check_record(&record)?;
                    self.retire_on_commit(&mut starting, &record.id, || {
                        ensure!(
                            self.db.set_installed_source_enabled(&record.id.0, false)?,
                            "漫画源已移除。"
                        );
                        Ok(())
                    })?;
                    record.enabled = false;
                    Ok(ImportOutcome::Disabled(record))
                } else {
                    let info = self.start_installed(&record)?;
                    record.enabled = true;
                    Ok(ImportOutcome::Loaded(record, Box::new(info)))
                }
            }
            Change::Remove(record) => {
                check_pending(&record.id, pending)?;
                self.remove(record, |id| Ok(self.db.remove_installed_source(id)?))
            }
        }
    }

    pub(super) fn remove(
        &self,
        record: InstalledSourceRecord,
        delete: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<ImportOutcome> {
        let mut starting = self.starting();
        self.check_record(&record)?;
        let path = self.managed_path(&record)?;
        self.retire_on_commit(&mut starting, &record.id, || {
            ensure!(delete(&record.id.0)?, "漫画源已移除。");
            Ok(())
        })?;
        remove_script(&path);
        Ok(ImportOutcome::Removed(record.id))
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
        let attribution = self.db.source_catalog(&meta.id.0)?;
        let ValidatedOrigin {
            source_url,
            catalog,
            update,
        } = origin.validate(&meta, previous, attribution.as_deref())?;
        let approved = matches!(origin, Origin::Confirmed(..) | Origin::ApprovedUpdate(..));
        if source_url.is_some() || update.is_some() {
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
        if let Some(existing) = previous
            && !approved
            && (catalog.is_none() || catalog != attribution.as_deref())
        {
            return Ok(ImportOutcome::NeedsReplaceConfirmation {
                existing_name: existing.name.clone(),
                incoming_name: meta.name,
                incoming_version: meta.version,
                source_id: meta.id,
                script,
                catalog: source_url
                    .filter(|url| update.is_none_or(|r| r.source_url.as_deref() != Some(url)))
                    .map(|url| {
                        Box::new(ConfirmationOrigin {
                            catalog_url: catalog.unwrap_or(url).to_owned(),
                            download_url: url.to_owned(),
                            from_catalog: catalog.is_some(),
                        })
                    }),
            });
        }
        ensure!(
            overwrite == previous.is_some(),
            "已安装的漫画源已更改，请重试。"
        );
        check_pending(&meta.id, pending)?;
        let record = InstalledSourceRecord {
            script_file,
            id: meta.id,
            name: meta.name,
            version: meta.version,
            source_url: source_url.map(str::to_owned),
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
            catalog,
            previous.map(|old| (old, attribution.as_deref())),
        )
    }

    fn commit_install(
        &self,
        mut record: InstalledSourceRecord,
        script: &str,
        records: &[InstalledSourceRecord],
        incoming_catalog: Option<&str>,
        expected: Option<(&InstalledSourceRecord, Option<&str>)>,
    ) -> Result<ImportOutcome> {
        let previous = expected.map(|(old, _)| old);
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
        let mut starting = self.starting();
        if let Err(error) = self.retire_on_commit(&mut starting, &record.id, || {
            if previous.is_none() {
                ensure!(
                    !self.installed()?.iter().any(|r| r.id == record.id),
                    "已安装的漫画源已更改，请重试。"
                );
            }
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
            Self::discard(&candidate, &store);
            remove_script(&path);
            return Err(error);
        }
        if let Some(path) = previous_path {
            remove_script(&path);
        }
        if record.enabled {
            Ok(ImportOutcome::Loaded(
                record,
                Box::new(self.publish(candidate, store)),
            ))
        } else {
            Self::discard(&candidate, &store);
            Ok(ImportOutcome::Disabled(record))
        }
    }
}
