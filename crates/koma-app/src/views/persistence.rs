use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    downloads::{DownloadManager, Started},
    sources::SourceManager,
};
use gpui::{Context, Task, prelude::*};
use koma_core::{
    ComicId, FavoriteImage, FavoriteImageId, PageLocation, ReadingDirection, ReadingMode,
    ReadingProgress, model::PageId,
};
use koma_storage::{AppPaths, DiskCache, DiskCacheStats, LibraryDb, StorageResult};

use super::AppShell;
#[cfg(test)]
use super::detail::OpenState;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SnapshotState {
    #[default]
    Loading,
    Ready,
    Failed,
}

#[derive(Default)]
pub(super) struct Persistence {
    pub(super) disk_cache: Option<Arc<DiskCache>>,
    pub(super) cache_stats: Option<DiskCacheStats>,
    cache_job: Option<Task<()>>,
    download_worker: Option<std::thread::JoinHandle<()>>,
    db: Arc<OnceLock<Result<LibraryDb, String>>>,
    pub(super) snapshot_state: SnapshotState,
    pub(super) pending: Option<Task<()>>,
    debounce: Option<Task<()>>,
    debounce_until: Option<Instant>,
    next_progress_gen: u64,
    dirty_progress: HashMap<ComicId, u64>,
    pub(super) notice: Option<String>,
    pub(super) saving: HashSet<PageId>,
    pub(super) removing: HashSet<FavoriteImageId>,
    pub(super) history_order: Vec<ComicId>,
    pub(super) history_dirty: bool,
}

struct LibrarySnapshot {
    disk_cache: StorageResult<DiskCache>,
    downloads: anyhow::Result<Started>,
    sources: anyhow::Result<(SourceManager, Vec<koma_core::InstalledSourceRecord>)>,
    directions: StorageResult<HashMap<ComicId, ReadingDirection>>,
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

fn persistable_cover(location: &PageLocation) -> bool {
    match location {
        PageLocation::LocalFile { .. } | PageLocation::ArchiveEntry { .. } => true,
        PageLocation::RemoteUrl { .. } => crate::sources::reusable_location(location),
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
            self.report(&format!("保存阅读进度失败。{}", result.errors.join("\n")));
        }
    }

    pub(super) fn report(&mut self, message: &str) {
        eprintln!("{message}");
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return;
        }
        match &mut self.notice {
            Some(existing) => {
                for line in trimmed
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    if !existing.lines().any(|present| present == line) {
                        existing.push('\n');
                        existing.push_str(line);
                    }
                }
            }
            None => self.notice = Some(trimmed.to_owned()),
        }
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
                        .report(&format!("图片缓存操作失败。{error}")),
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
                                directions: db.list_all_comic_reading_directions(),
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
                    Err(error) => {
                        shell.persistence.snapshot_state = SnapshotState::Failed;
                        shell.persistence.report(&format!(
                            "书架数据库不可用，收藏和阅读进度无法保存。{error}"
                        ));
                        shell.settle_source_open(cx);
                        shell.resume_snapshot_open(cx);
                    }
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
            Err(error) => self.persistence.report(&format!("磁盘缓存不可用。{error}")),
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
                    while let Some(first) = updates.recv().await {
                        let mut batch = vec![first];
                        while let Ok(next) = updates.try_recv() {
                            batch.push(next);
                        }
                        if shell
                            .update(cx, |shell, cx| {
                                let Some(manager) = &mut shell.downloads else {
                                    return;
                                };
                                let route = shell.history.current().clone();
                                let mut should_notify =
                                    matches!(route, crate::router::Route::Downloads);
                                for update in batch {
                                    match &update {
                                        crate::downloads::Update::Changed(task, chapter) => {
                                            if let Some(error) = &task.error {
                                                shell.toast.show(
                                                    format!(
                                                        "{} · {}。{error}",
                                                        task.comic_title, task.chapter_title
                                                    ),
                                                    cx,
                                                );
                                                should_notify = true;
                                            }
                                            if matches!(
                                                &route,
                                                crate::router::Route::ComicDetail(id)
                                                    if id == &task.comic_id
                                            ) {
                                                let prev_status = manager
                                                    .task(&task.comic_id, &task.chapter_id)
                                                    .map(|old| old.status);
                                                if chapter.is_some()
                                                    || prev_status != Some(task.status)
                                                {
                                                    should_notify = true;
                                                }
                                            }
                                        }
                                        crate::downloads::Update::Removed((comic_id, _)) => {
                                            if matches!(
                                                &route,
                                                crate::router::Route::ComicDetail(id)
                                                    if id == comic_id
                                            ) {
                                                should_notify = true;
                                            }
                                        }
                                        crate::downloads::Update::Error(_) => {
                                            should_notify = true;
                                        }
                                    }
                                    match manager.apply(update) {
                                        Ok(Some(dir)) => {
                                            let tiles = shell.media.invalidate_local_dir(&dir);
                                            if !tiles.is_empty() {
                                                should_notify = true;
                                            }
                                            for tile in tiles {
                                                cx.drop_image(tile, None);
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            shell.persistence.report(&e.to_string());
                                            should_notify = true;
                                        }
                                    }
                                }
                                if should_notify {
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(e) => self.persistence.report(&format!("下载队列初始化失败。{e}")),
        }
        match snapshot.directions {
            Ok(directions) => {
                for (comic, direction) in directions {
                    self.comic_reading_directions
                        .entry(comic)
                        .or_insert(direction);
                }
                if let Some(reader) = &mut self.reader
                    && let Some(&direction) = self
                        .comic_reading_directions
                        .get(&reader.progress().comic_id)
                {
                    reader.set_direction(direction);
                }
            }
            Err(error) => self
                .persistence
                .report(&format!("无法读取漫画阅读方向。{error}")),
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
                .report(&format!("无法读取漫画阅读模式。{error}")),
        }
        match snapshot.progress {
            Ok(rows) => {
                for row in rows {
                    self.reading_progress
                        .entry(row.comic_id.clone())
                        .or_insert(row);
                }
                self.persistence.history_dirty = true;
                self.persistence.snapshot_state = SnapshotState::Ready;
            }
            Err(error) => {
                self.persistence.snapshot_state = SnapshotState::Failed;
                self.persistence
                    .report(&format!("无法读取阅读进度。{error}"));
            }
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
                .report(&format!("无法读取收藏图片。{error}")),
        }
        match snapshot.sources {
            Ok((manager, records)) => self.restore_sources(manager, records, cx),
            Err(e) => {
                if self.persistence.disk_cache.is_some() {
                    self.media.set_sources(
                        None,
                        self.persistence.disk_cache.clone(),
                        self.config.decode_cache_mib,
                        cx,
                    );
                }
                self.persistence.report(&format!("漫画源初始化失败。{e}"));
                self.settle_source_open(cx);
            }
        }
        self.resume_snapshot_open(cx);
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
        self.write_db_with_notify(cx, action, true, write, complete);
    }

    fn write_db_with_notify<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        action: &'static str,
        notify_on_success: bool,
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
                let mut failed = false;
                let saved = match result {
                    Ok(value) => Some(value),
                    Err(error) => {
                        failed = true;
                        shell.persistence.report(&format!("{action}失败。{error}"));
                        None
                    }
                };
                let notice_len = shell.persistence.notice.as_ref().map_or(0, String::len);
                complete(shell, saved, cx);
                if notify_on_success
                    || failed
                    || shell.persistence.notice.as_ref().map_or(0, String::len) != notice_len
                {
                    cx.notify();
                }
            }) {
                eprintln!("Updating library write status: {error}");
            }
        }));
    }

    pub(super) fn remove_history(&mut self, comic: Option<ComicId>, cx: &mut Context<Self>) {
        if self.open.comic().is_some_and(|pending| {
            comic.as_ref().map_or_else(
                || {
                    matches!(
                        self.history.active_sidebar_route(),
                        crate::router::Route::History
                    )
                },
                |id| id == pending,
            )
        }) {
            self.open.cancel();
        }
        // Remove dirty entries before queuing the delete behind in-flight saves.
        // A later read of the same comic will have its own generation.
        let removed: Vec<_> = self
            .reading_progress
            .extract_if(|id, _| comic.as_ref().is_none_or(|key| id == key))
            .collect();
        for (id, _) in &removed {
            self.persistence.dirty_progress.remove(id);
        }
        self.persistence.history_dirty = true;
        self.write_db(
            cx,
            "删除阅读历史",
            move |db| {
                if let Some(id) = comic {
                    db.delete_reading_progress(&id)?;
                } else {
                    db.clear_all_reading_progress()?;
                }
                Ok(())
            },
            move |shell, result, _| {
                if result.is_none() {
                    for (id, row) in removed {
                        if !shell.reading_progress.contains_key(&id) {
                            shell.record_progress(row);
                        }
                    }
                }
            },
        );
        cx.notify();
    }

    fn current_progress(&self) -> Option<ReadingProgress> {
        let mut progress = self.reader.as_ref()?.progress();
        if let Some(detail) = &self.detail
            && detail.summary.id == progress.comic_id
        {
            progress.comic_title = Some(detail.summary.title.clone());
            progress.chapter_title = detail
                .chapters
                .iter()
                .find(|ch| ch.id == progress.chapter_id)
                .map(|ch| ch.title.clone());
            progress.cover = detail
                .summary
                .cover
                .as_ref()
                .filter(|cover| persistable_cover(cover))
                .cloned();
        }
        if progress.cover.is_none() {
            progress.cover = self
                .reading_progress
                .get(&progress.comic_id)
                .and_then(|old| old.cover.as_ref())
                .filter(|cover| persistable_cover(cover))
                .cloned();
        }
        Some(progress)
    }

    pub(super) fn begin_progress(&mut self, cx: &mut Context<Self>) {
        // Reopening the same page still moves the book to the top of History.
        if let Some(progress) = self.current_progress() {
            self.record_progress(progress);
            self.debounce_progress(cx);
        }
    }

    fn record_progress(&mut self, progress: ReadingProgress) {
        self.persistence.mark_dirty(progress.comic_id.clone());
        self.persistence.history_dirty = true;
        self.reading_progress
            .insert(progress.comic_id.clone(), progress);
    }

    pub(super) fn schedule_progress(&mut self, cx: &mut Context<Self>) {
        let Some((comic_id, chapter_id, page_index, scroll_fraction, total_pages)) =
            self.reader.as_ref().map(super::reader::ReaderView::cursor)
        else {
            return;
        };
        if let Some(old) = self.reading_progress.get_mut(&comic_id) {
            if old.chapter_id == chapter_id
                && old.page_index == page_index
                && (old.scroll_fraction - scroll_fraction).abs() < f32::EPSILON
            {
                return;
            }
            if old.chapter_id == chapter_id {
                old.page_index = page_index;
                old.scroll_fraction = scroll_fraction;
                old.total_pages = Some(total_pages);
                old.updated_at_unix = timestamp();
                if self.persistence.history_order.first() != Some(&comic_id) {
                    self.persistence.history_dirty = true;
                }
                self.persistence.mark_dirty(comic_id);
                self.debounce_progress(cx);
                return;
            }
        }
        let Some(progress) = self.current_progress() else {
            return;
        };
        self.record_progress(progress);
        self.debounce_progress(cx);
    }

    fn debounce_progress(&mut self, cx: &mut Context<Self>) {
        self.persistence.debounce_until = Some(Instant::now() + Duration::from_millis(450));
        if self.persistence.debounce.is_some() {
            return;
        }
        self.persistence.debounce = Some(cx.spawn(async move |shell, cx| {
            loop {
                let remaining = shell
                    .update(cx, |shell, _| {
                        shell
                            .persistence
                            .debounce_until
                            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                    })
                    .ok()
                    .flatten();
                let Some(wait) = remaining else {
                    break;
                };
                if wait.is_zero() {
                    if let Err(error) = shell.update(cx, Self::flush_progress) {
                        eprintln!("Saving reading position: {error}");
                    }
                    break;
                }
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    pub(super) fn flush_progress(&mut self, cx: &mut Context<Self>) {
        self.persistence.debounce = None;
        self.persistence.debounce_until = None;
        if let Some(progress) = self.current_progress()
            && self
                .reading_progress
                .get(&progress.comic_id)
                .is_none_or(|old| !same_position(old, &progress))
        {
            self.record_progress(progress);
        }
        let batch = self.persistence.progress_batch(&self.reading_progress);
        if batch.is_empty() {
            return;
        }
        self.write_db_with_notify(
            cx,
            "保存阅读进度",
            false,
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
mod tests;
