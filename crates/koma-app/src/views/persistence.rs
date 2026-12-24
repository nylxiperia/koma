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
    ComicId, ComicSummary, FavoriteComic, FavoriteImage, FavoriteImageId, ReadingMode,
    ReadingProgress, model::PageId,
};
use koma_storage::{AppPaths, LibraryDb, StorageResult};

use super::AppShell;

#[derive(Default)]
pub(super) struct Persistence {
    download_worker: Option<std::thread::JoinHandle<()>>,
    db: Arc<OnceLock<Result<LibraryDb, String>>>,
    pub(super) pending: Option<Task<()>>,
    pub(super) export: Option<Task<()>>,
    debounce: Option<Task<()>>,
    next_progress_gen: u64,
    dirty_progress: HashMap<ComicId, u64>,
    pub(super) error: Option<String>,
    comics: HashMap<ComicId, PendingFavorite>,
    pub(super) saving: HashSet<PageId>,
    pub(super) removing: HashSet<FavoriteImageId>,
}

struct LibrarySnapshot {
    downloads: anyhow::Result<Started>,
    comics: StorageResult<Vec<FavoriteComic>>,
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

// Optimistic toggles can arrive faster than SQLite acknowledgements.
struct PendingFavorite {
    confirmed: bool,
    remaining: usize,
}

impl PendingFavorite {
    fn complete(&mut self, saved: Option<bool>) -> Option<bool> {
        if let Some(value) = saved {
            self.confirmed = value;
        }
        self.remaining -= 1;
        (self.remaining == 0).then_some(self.confirmed)
    }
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
        self.error = Some(message);
    }
}

impl AppShell {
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
            .set_sources(None, self.config.decode_cache_mib, cx);
        cx.background_spawn(async move {
            if let Some(worker) = worker
                && worker.join().is_err()
            {
                eprintln!("Download worker terminated unexpectedly");
            }
            drop((sources, db));
        })
    }

    pub(super) fn start_database(&mut self, paths: &AppPaths, cx: &mut Context<Self>) {
        let db_path = paths.library_db();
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
                                downloads: DownloadManager::start(
                                    db.clone(),
                                    &downloads_dir,
                                    sources.as_ref().ok().map(|(manager, _)| manager.clone()),
                                ),
                                comics: db.list_favorite_comics(),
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
        match snapshot.comics {
            Ok(comics) => {
                for comic in comics {
                    let id = comic.summary.id.clone();
                    if let Some(pending) = self.persistence.comics.get_mut(&id) {
                        pending.confirmed = true;
                    } else {
                        self.favorite_comic_ids.insert(id);
                        self.favorite_comics.push(comic);
                    }
                }
            }
            Err(error) => self
                .persistence
                .report(format!("无法读取收藏漫画。{error}")),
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

    pub(super) fn toggle_comic(&mut self, summary: ComicSummary, cx: &mut Context<Self>) {
        let id = summary.id.clone();
        let favorite = !self.favorite_comic_ids.contains(&id);
        self.persistence
            .comics
            .entry(id.clone())
            .or_insert(PendingFavorite {
                confirmed: !favorite,
                remaining: 0,
            })
            .remaining += 1;
        let entry = FavoriteComic {
            summary,
            added_at_unix: timestamp(),
            group_name: None,
        };
        self.set_favorite(&entry, favorite);
        let saved_entry = entry.clone();
        cx.notify();
        self.write_db(
            cx,
            "更新漫画收藏",
            move |db| {
                if favorite {
                    db.add_favorite_comic(&saved_entry)?;
                } else {
                    db.remove_favorite_comic(&saved_entry.summary.id)?;
                }
                Ok(favorite)
            },
            move |shell, result, _| {
                if let Some(pending) = shell.persistence.comics.get_mut(&id)
                    && let Some(confirmed) = pending.complete(result)
                {
                    shell.persistence.comics.remove(&id);
                    shell.set_favorite(&entry, confirmed);
                }
            },
        );
    }

    fn set_favorite(&mut self, entry: &FavoriteComic, favorite: bool) {
        let id = &entry.summary.id;
        let changed = if favorite {
            self.favorite_comic_ids.insert(id.clone())
        } else {
            self.favorite_comic_ids.remove(id)
        };
        if changed {
            if favorite {
                self.favorite_comics.insert(0, entry.clone());
            } else {
                self.favorite_comics.retain(|comic| &comic.summary.id != id);
            }
        }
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
        assert!(persistence.error.is_some());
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

    #[test]
    fn failed_rapid_toggles_revert_to_last_confirmed_favorite() {
        let mut pending = PendingFavorite {
            confirmed: false,
            remaining: 3,
        };
        assert_eq!(pending.complete(Some(true)), None);
        assert_eq!(pending.complete(None), None);
        assert_eq!(pending.complete(None), Some(true));
    }
}
