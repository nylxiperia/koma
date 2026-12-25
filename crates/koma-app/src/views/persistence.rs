use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    downloads::{DownloadManager, Started},
    sources::SourceManager,
};
use gpui::{Context, Task, prelude::*};
use koma_core::{
    ComicId, FavoriteImage, FavoriteImageId, ReadingMode, ReadingProgress, model::PageId,
};
use koma_storage::{AppPaths, DiskCache, DiskCacheStats, LibraryDb, StorageResult};

use super::AppShell;

#[derive(Default)]
pub(super) struct Persistence {
    pub(super) disk_cache: Option<Arc<DiskCache>>,
    pub(super) cache_stats: Option<DiskCacheStats>,
    cache_job: Option<Task<()>>,
    download_worker: Option<std::thread::JoinHandle<()>>,
    db: Arc<OnceLock<Result<LibraryDb, String>>>,
    pub(super) pending: Option<Task<()>>,
    debounce: Option<Task<()>>,
    next_progress_gen: u64,
    dirty_progress: HashMap<ComicId, u64>,
    pub(super) notice: Option<String>,
    pub(super) saving: HashSet<PageId>,
    pub(super) removing: HashSet<FavoriteImageId>,
}

struct LibrarySnapshot {
    disk_cache: StorageResult<DiskCache>,
    downloads: anyhow::Result<Started>,
    sources: anyhow::Result<(SourceManager, Vec<koma_core::InstalledSourceRecord>)>,
    modes: StorageResult<HashMap<ComicId, ReadingMode>>,
    progress: StorageResult<Vec<ReadingProgress>>,
    images: StorageResult<Vec<FavoriteImage>>,
}

type ProgressBatch = Vec<(ComicId, ReadingProgress, u64)>;

#[derive(Default)]
struct ProgressResult {
    saved: Vec<(ComicId, u64)>,
    errors: Vec<String>,
}

fn write_progress(
    batch: ProgressBatch,
    mut upsert: impl FnMut(&ReadingProgress) -> StorageResult<()>,
) -> ProgressResult {
    let mut result = ProgressResult::default();
    for (id, progress, generation) in batch {
        match upsert(&progress) {
            Ok(()) => result.saved.push((id, generation)),
            Err(error) => result.errors.push(format!("{}。{error}", id.raw_id)),
        }
    }
    result
}

fn same_position(old: &ReadingProgress, current: &ReadingProgress) -> bool {
    old.chapter_id == current.chapter_id
        && old.page_index == current.page_index
        && (old.scroll_fraction - current.scroll_fraction).abs() < f32::EPSILON
}

pub(crate) fn timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

impl Persistence {
    fn mark_dirty(&mut self, id: ComicId) {
        self.next_progress_gen += 1;
        self.dirty_progress.insert(id, self.next_progress_gen);
    }

    fn progress_batch(&self, positions: &HashMap<ComicId, ReadingProgress>) -> ProgressBatch {
        self.dirty_progress
            .iter()
            .filter_map(|(id, &generation)| {
                Some((id.clone(), positions.get(id)?.clone(), generation))
            })
            .collect()
    }

    fn complete_progress(&mut self, result: ProgressResult) {
        for (id, generation) in result.saved {
            if self.dirty_progress.get(&id) == Some(&generation) {
                self.dirty_progress.remove(&id);
            }
        }
        if !result.errors.is_empty() {
            self.report(format!("保存阅读进度失败。{}", result.errors.join("\n")));
        }
    }

    pub(super) fn report(&mut self, message: String) {
        eprintln!("{message}");
        self.notice = Some(message);
    }
}

impl AppShell {
    pub(super) fn clear_image_cache(&mut self, cx: &mut Context<Self>) {
        self.media.reset(self.config.decode_cache_mib, cx);
        self.update_cache(true, cx);
        cx.notify();
    }

    pub(super) fn refresh_cache_stats(&mut self, cx: &mut Context<Self>) {
        self.update_cache(false, cx);
    }

    fn update_cache(&mut self, clear: bool, cx: &mut Context<Self>) {
        let Some(cache) = self.persistence.disk_cache.clone() else {
            return;
        };
        // Serialize stats reads with clears, including rapid navigation back to Settings.
        let previous = self.persistence.cache_job.take();
        self.persistence.cache_job = Some(cx.spawn(async move |shell, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_spawn(async move {
                    if clear {
                        cache.clear()?;
                    }
                    cache.stats()
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                if clear {
                    // Discard any reads that raced the background disk clear.
                    shell.media.reset(shell.config.decode_cache_mib, cx);
                }
                match result {
                    Ok(stats) => shell.persistence.cache_stats = Some(stats),
                    Err(error) => shell
                        .persistence
                        .report(format!("图片缓存操作失败。{error}")),
                }
                cx.notify();
            }) {
                eprintln!("Updating image cache stats: {error}");
            }
        }));
    }

    // The final Venera handle joins its JS worker. Release it and the SQLite
    // connection on a background thread after the shutdown write barrier.
    pub fn close_services(&mut self, cx: &mut Context<Self>) -> Task<()> {
        if let Some(manager) = self.downloads.take() {
            manager.shutdown();
        }
        let worker = self.persistence.download_worker.take();
        let db = std::mem::take(&mut self.persistence.db);
        let sources = self.sources.take();
        self.media
            .set_sources(None, None, self.config.decode_cache_mib, cx);
        let cache = self.persistence.disk_cache.take();
        let cache_job = self.persistence.cache_job.take();
        cx.background_spawn(async move {
            if let Some(job) = cache_job {
                job.await;
            }
            if let Some(worker) = worker
                && worker.join().is_err()
            {
                eprintln!("Download worker terminated unexpectedly");
            }
            drop((sources, db, cache));
        })
    }

    pub(super) fn start_database(&mut self, paths: &AppPaths, cx: &mut Context<Self>) {
        let db_path = paths.library_db();
        let cache_dir = paths.cache_dir.clone();
        let max_bytes = u64::from(self.config.disk_cache_mib) * 1024 * 1024;
        let images_dir = paths.favorite_images_dir();
        let sources_dir = paths.sources_dir();
        let downloads_dir = paths.downloads_dir();
        let slot = self.persistence.db.clone();
        self.persistence.pending = Some(cx.spawn(async move |shell, cx| {
            let result = cx
                .background_spawn(async move {
                    let db = slot.get_or_init(|| {
                        LibraryDb::open(db_path, images_dir).map_err(|error| error.to_string())
                    });
                    db.as_ref()
                        .map(|db| {
                            let sources =
                                SourceManager::new(db.clone(), &sources_dir).and_then(|manager| {
                                    let records = manager.installed()?;
                                    Ok((manager, records))
                                });
                            LibrarySnapshot {
                                disk_cache: DiskCache::open(cache_dir, max_bytes),
                                downloads: DownloadManager::start(
                                    db.clone(),
                                    &downloads_dir,
                                    sources.as_ref().ok().map(|(manager, _)| manager.clone()),
                                ),
                                sources,
                                modes: db.list_all_comic_reading_modes(),
                                progress: db.list_all_reading_progress(),
                                images: db.list_favorite_images(),
                            }
                        })
                        .map_err(Clone::clone)
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                match result {
                    Ok(snapshot) => shell.merge_library(snapshot, cx),
                    Err(error) => shell
                        .persistence
                        .report(format!("书架数据库不可用，收藏和阅读进度无法保存。{error}")),
                }
                cx.notify();
            }) {
                eprintln!("Updating library snapshot: {error}");
            }
        }));
    }

    fn merge_library(&mut self, snapshot: LibrarySnapshot, cx: &mut Context<Self>) {
        match snapshot.disk_cache {
            Ok(cache) => {
                self.persistence.disk_cache = Some(Arc::new(cache));
                if matches!(self.history.current(), crate::router::Route::Settings) {
                    self.refresh_cache_stats(cx);
                }
            }
            Err(error) => self.persistence.report(format!("磁盘缓存不可用。{error}")),
        }
        match snapshot.downloads {
            Ok(Started {
                manager,
                mut updates,
                worker,
            }) => {
                self.downloads = Some(manager);
                self.persistence.download_worker = Some(worker);
                cx.spawn(async move |shell, cx| {
                    while let Some(update) = updates.recv().await {
                        if shell
                            .update(cx, |shell, cx| {
                                let Some(manager) = &mut shell.downloads else {
                                    return;
                                };
                                if let crate::downloads::Update::Changed(task, _) = &update
                                    && let Some(error) = &task.error
                                {
                                    shell.toast.show(
                                        format!(
                                            "{} · {}。{error}",
                                            task.comic_title, task.chapter_title
                                        ),
                                        cx,
                                    );
                                }
                                match manager.apply(update) {
                                    Ok(Some(dir)) => {
                                        for tile in shell.media.invalidate_local_dir(&dir) {
                                            cx.drop_image(tile, None);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => shell.persistence.report(e.to_string()),
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(e) => self.persistence.report(format!("下载队列初始化失败。{e}")),
        }
        match snapshot.sources {
            Ok((manager, records)) => self.restore_sources(manager, records, cx),
            Err(e) => self.persistence.report(format!("漫画源初始化失败。{e}")),
        }
        match snapshot.modes {
            Ok(modes) => {
                for (comic, mode) in modes {
                    self.comic_reading_modes.entry(comic).or_insert(mode);
                }
                // A local scan can finish before the startup snapshot. Respect
                // an explicit selection made while that snapshot was in flight.
                if let Some(reader) = &mut self.reader
                    && let Some(&mode) = self.comic_reading_modes.get(&reader.progress().comic_id)
                    && reader.mode() != mode
                {
                    reader.set_mode(mode);
                    self.schedule_progress(cx);
                }
            }
            Err(error) => self
                .persistence
                .report(format!("无法读取漫画阅读模式。{error}")),
        }
        match snapshot.progress {
            Ok(rows) => {
                for row in rows {
                    self.reading_progress
                        .entry(row.comic_id.clone())
                        .or_insert(row);
                }
            }
            Err(error) => self
                .persistence
                .report(format!("无法读取阅读进度。{error}")),
        }
        match snapshot.images {
            Ok(images) if self.favorite_images.is_empty() => self.favorite_images = images,
            Ok(images) => {
                let existing: HashSet<_> = self
                    .favorite_images
                    .iter()
                    .map(|image| image.id.clone())
                    .collect();
                self.favorite_images.extend(
                    images
                        .into_iter()
                        .filter(|image| !existing.contains(&image.id)),
                );
            }
            Err(error) => self
                .persistence
                .report(format!("无法读取收藏图片。{error}")),
        }
    }

    // Await the previous operation before starting any I/O. The tail therefore
    // also serves as a shutdown barrier for encoded image copies and removals.
    pub(super) fn write_db<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        action: &'static str,
        write: impl FnOnce(&LibraryDb) -> anyhow::Result<T> + Send + 'static,
        complete: impl FnOnce(&mut Self, Option<T>, &mut Context<Self>) + 'static,
    ) {
        let previous = self.persistence.pending.take();
        let slot = self.persistence.db.clone();
        self.persistence.pending = Some(cx.spawn(async move |shell, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let result = cx
                .background_spawn(async move {
                    match slot.get() {
                        Some(Ok(db)) => write(db),
                        Some(Err(error)) => anyhow::bail!("书架数据库不可用。{error}"),
                        None => anyhow::bail!("书架数据库尚未初始化。"),
                    }
                })
                .await;
            if let Err(error) = shell.update(cx, |shell, cx| {
                let saved = match result {
                    Ok(value) => Some(value),
                    Err(error) => {
                        shell.persistence.report(format!("{action}失败。{error}"));
                        None
                    }
                };
                complete(shell, saved, cx);
                cx.notify();
            }) {
                eprintln!("Updating library write status: {error}");
            }
        }));
    }

    fn record_progress(&mut self, progress: ReadingProgress) {
        self.persistence.mark_dirty(progress.comic_id.clone());
        self.reading_progress
            .insert(progress.comic_id.clone(), progress);
    }

    pub(super) fn schedule_progress(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = &self.reader else { return };
        let progress = reader.progress();
        if !self
            .persistence
            .dirty_progress
            .contains_key(&progress.comic_id)
            && self
                .reading_progress
                .get(&progress.comic_id)
                .is_some_and(|old| same_position(old, &progress))
        {
            return;
        }
        self.record_progress(progress);
        let timer = cx.background_executor().timer(Duration::from_millis(450));
        self.persistence.debounce = Some(cx.spawn(async move |shell, cx| {
            timer.await;
            if let Err(error) = shell.update(cx, Self::flush_progress) {
                eprintln!("Saving reading position: {error}");
            }
        }));
    }

    pub(super) fn flush_progress(&mut self, cx: &mut Context<Self>) {
        self.persistence.debounce = None;
        if let Some(reader) = &self.reader {
            let progress = reader.progress();
            if self
                .reading_progress
                .get(&progress.comic_id)
                .is_none_or(|old| !same_position(old, &progress))
            {
                self.record_progress(progress);
            }
        }
        let batch = self.persistence.progress_batch(&self.reading_progress);
        if batch.is_empty() {
            return;
        }
        self.write_db(
            cx,
            "保存阅读进度",
            move |db| Ok(write_progress(batch, |row| db.upsert_reading_progress(row))),
            |shell, result, _| {
                if let Some(result) = result {
                    shell.persistence.complete_progress(result);
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koma_core::{ChapterId, SourceId};

    fn progress(book: &str, page_index: usize) -> ReadingProgress {
        ReadingProgress {
            comic_id: ComicId {
                source_id: SourceId::local(),
                raw_id: book.into(),
            },
            chapter_id: ChapterId("chapter".into()),
            page_index,
            scroll_fraction: 0.25,
            updated_at_unix: 1,
        }
    }

    #[test]
    fn settings_refresh_and_clear_both_cache_layers() -> anyhow::Result<()> {
        use koma_core::{AppConfig, PageLocation};
        use koma_storage::ConfigStore;
        let root = tempfile::tempdir()?;
        let paths = AppPaths::under_root(root.path());
        paths.ensure_all()?;
        let file = root.path().join("page.png");
        image::RgbaImage::new(2, 2).save(&file)?;
        let page = PageLocation::LocalFile {
            path: file.to_string_lossy().into_owned(),
        };
        DiskCache::open(&paths.cache_dir, 4096)?.put("sample", b"abc")?;
        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            cx.spawn(async move |cx| {
                if let Some(startup) = shell.update(cx, |s, _| s.persistence.pending.take()) {
                    startup.await;
                }
                let stats = shell.update(cx, |s, cx| {
                    s.history.navigate(crate::router::Route::Settings);
                    s.load_route(cx);
                    s.persistence.cache_job.take()
                });
                if let Some(stats) = stats {
                    stats.await;
                }
                let clear = shell.update(cx, |s, cx| {
                    assert_eq!(
                        s.persistence.cache_stats.map(|stats| stats.total_bytes),
                        Some(3)
                    );
                    s.media.mount_local_page(page.clone());
                    assert!(matches!(s.media.get(&page), Some(Ok(_))));
                    s.clear_image_cache(cx);
                    assert!(s.media.get(&page).is_none());
                    // A frame can repopulate L1 before the clear completion runs.
                    s.media.mount_local_page(page.clone());
                    assert!(s.media.get(&page).is_some());
                    s.persistence.cache_job.take()
                });
                if let Some(clear) = clear {
                    clear.await;
                }
                shell.update(cx, |s, _| {
                    assert!(s.media.get(&page).is_none());
                    assert_eq!(s.persistence.cache_stats, Some(DiskCacheStats::default()));
                });
                shell.update(cx, AppShell::close_services).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        Ok(())
    }

    #[test]
    fn shutdown_waits_for_startup_and_saves_the_early_reader_position() -> anyhow::Result<()> {
        use koma_core::AppConfig;
        use koma_storage::{AppPaths, ConfigStore};

        let root = std::env::temp_dir().join(format!(
            "koma-startup-{}-{}",
            std::process::id(),
            timestamp()
        ));
        std::fs::create_dir(&root)?;
        let paths = AppPaths::under_root(&root);
        let db = LibraryDb::open(paths.library_db(), paths.favorite_images_dir())?;
        db.upsert_reading_progress(&progress("book", 1))?;
        db.upsert_reading_progress(&progress("other", 3))?;
        for book in ["book", "other"] {
            db.upsert_comic_reading_mode(
                &progress(book, 0).comic_id,
                ReadingMode::HorizontalContinuous,
                1,
            )?;
        }

        gpui_platform::headless().run(move |cx| {
            let store = ConfigStore::new(paths.config_file());
            let shell = cx.new(|cx| AppShell::new(AppConfig::default(), store, &paths, cx));
            // Queue shutdown before the startup task can publish its snapshot.
            let pending = shell.update(cx, |shell, cx| {
                shell.comic_reading_modes.insert(
                    progress("book", 0).comic_id,
                    ReadingMode::VerticalContinuous,
                );
                shell.record_progress(progress("book", 2));
                shell.take_pending_saves(cx)
            });
            cx.spawn(async move |cx| {
                for task in pending.into_iter().flatten() {
                    task.await;
                }
                cx.update(|cx| {
                    let shell = shell.read(cx);
                    assert!(shell.persistence.dirty_progress.is_empty());
                    assert_eq!(
                        shell.comic_reading_modes[&progress("book", 0).comic_id],
                        ReadingMode::VerticalContinuous
                    );
                    assert_eq!(
                        shell.comic_reading_modes[&progress("other", 0).comic_id],
                        ReadingMode::HorizontalContinuous
                    );
                    for expected in [progress("book", 2), progress("other", 3)] {
                        assert_eq!(
                            shell.reading_progress.get(&expected.comic_id),
                            Some(&expected)
                        );
                    }
                    cx.quit();
                });
            })
            .detach();
        });
        let expected = progress("book", 2);
        assert_eq!(db.get_reading_progress(&expected.comic_id)?, Some(expected));
        drop(db);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn next_flush_retries_only_failed_positions_without_another_page_turn() {
        let mut persistence = Persistence::default();
        let positions = [progress("first", 2), progress("second", 5)]
            .into_iter()
            .map(|row| (row.comic_id.clone(), row))
            .collect::<HashMap<_, _>>();
        for id in positions.keys() {
            persistence.mark_dirty(id.clone());
        }
        let result = write_progress(persistence.progress_batch(&positions), |row| {
            if row.comic_id.raw_id == "first" {
                Err(koma_storage::StorageError::DatabaseLockPoisoned)
            } else {
                Ok(())
            }
        });
        persistence.complete_progress(result);
        assert!(persistence.notice.is_some());
        let retry = persistence.progress_batch(&positions);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].1, progress("first", 2));
        persistence.complete_progress(write_progress(retry, |_| Ok(())));
        assert!(persistence.dirty_progress.is_empty());
    }

    #[test]
    fn earlier_completion_cannot_clear_newer_position() {
        let mut persistence = Persistence::default();
        let id = progress("book", 1).comic_id;
        let mut positions = HashMap::from([(id.clone(), progress("book", 1))]);
        persistence.mark_dirty(id.clone());
        let first = persistence.progress_batch(&positions);
        positions.insert(id.clone(), progress("book", 2));
        persistence.mark_dirty(id);
        persistence.complete_progress(write_progress(first, |_| Ok(())));
        let latest = persistence.progress_batch(&positions);
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].1.page_index, 2);
        persistence.complete_progress(write_progress(latest, |_| Ok(())));
        assert!(persistence.dirty_progress.is_empty());
    }
}
