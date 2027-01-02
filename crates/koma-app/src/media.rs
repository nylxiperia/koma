//! Background I/O and decoding, plus a UI-owned window of GPUI textures.
mod pipeline;
#[cfg(test)]
mod tests;

use crate::{sources::SourceManager, views::AppShell};
use gpui::{App, RenderImage, Window, prelude::*};
use koma_core::{ChapterId, ComicId, PageLocation};
use koma_storage::DiskCache;
use pipeline::{Kind, Limits, Pipeline};
pub use pipeline::{PageReader, RenderedPage};
use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap, HashSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
};
use tokio_util::sync::CancellationToken;

type LoadResult = Option<Result<RenderedPage, String>>;
type Mounts = HashMap<PageLocation, LoadResult>;

type JobKey = (Kind, PageLocation);

struct ActiveJob {
    token: CancellationToken,
    // A prefetch may become visible while its source request is still pending.
    render: AtomicBool,
    speculative: AtomicBool,
}

impl ActiveJob {
    fn new(render: bool) -> Self {
        Self {
            token: CancellationToken::new(),
            render: AtomicBool::new(render),
            speculative: AtomicBool::new(!render),
        }
    }

    fn should_render(&self) -> bool {
        self.render.load(AtomicOrdering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Prefetch = 0,
    VisibleThumbOrCover = 1,
    ActivePage = 2,
}

struct Job {
    priority: Priority,
    seq: u64,
    key: JobKey,
    render: bool,
}

impl Ord for Job {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.priority, Reverse(self.seq)).cmp(&(other.priority, Reverse(other.seq)))
    }
}

impl PartialOrd for Job {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Job {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Job {}

impl Drop for MediaWindow {
    fn drop(&mut self) {
        for job in self.loading.values() {
            job.token.cancel();
        }
    }
}

/// Only the UI thread owns this map. Keep IDs stable across frames, and
/// explicitly release atlas entries when they leave the working set.
pub struct MediaWindow {
    pub(crate) pipeline_gen: u64,
    pipeline: Arc<Pipeline>,
    kind: Kind,
    mounted: Mounts,
    thumb_kind: Kind,
    thumb_mounted: Mounts,
    // Keep the last visible-first priority order. Refill our bounded job slots
    // after completions without re-mounting the drawer on every prepaint.
    thumb_order: Vec<PageLocation>,
    refill_thumbs: bool,
    thumb_visible: usize,
    loading: HashMap<JobKey, Arc<ActiveJob>>,
    // Local replacement invalidates any late cache insert. Scrolling away
    // only cancels rendering and must preserve previously cached pixels.
    invalidated: HashSet<JobKey>,
    pending: BinaryHeap<Job>,
    sequence: u64,
    retired_loads: usize,
    // Attempt each speculative load once per window, even on failure or eviction.
    prefetched: HashSet<PageLocation>,
    // Fast-path cache to avoid per-frame reconciliation churn on unchanged windows.
    main_dirty: bool,
    last_mounted: Vec<PageLocation>,
    last_prefetch: Vec<PageLocation>,
}

impl MediaWindow {
    pub fn new(
        budget: u32,
        sources: Option<SourceManager>,
        disk_cache: Option<Arc<DiskCache>>,
    ) -> Self {
        Self::with_limits(budget, sources, disk_cache, Limits::default())
    }

    fn with_limits(
        budget: u32,
        sources: Option<SourceManager>,
        disk_cache: Option<Arc<DiskCache>>,
        limits: Limits,
    ) -> Self {
        Self {
            pipeline_gen: 0,
            pipeline: Arc::new(Pipeline::new(budget, sources, disk_cache, limits)),
            kind: Kind::Cover,
            mounted: HashMap::new(),
            thumb_kind: Kind::PageThumb(None),
            thumb_mounted: HashMap::new(),
            thumb_order: Vec::new(),
            refill_thumbs: false,
            thumb_visible: 0,
            loading: HashMap::new(),
            invalidated: HashSet::new(),
            pending: BinaryHeap::new(),
            sequence: 0,
            retired_loads: 0,
            prefetched: HashSet::new(),
            main_dirty: true,
            last_mounted: Vec::new(),
            last_prefetch: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn mount_local_page(&mut self, location: PageLocation) {
        self.kind = Kind::Page(None);
        let result = self.pipeline.load(&self.kind, &location, true);
        self.mounted.insert(location, result);
    }

    pub fn page_reader(&self) -> PageReader {
        self.pipeline.reader.clone()
    }

    /// Return any mounted atlas entries to the UI for release. Keep in-flight
    /// loads counted, then evict their late cache writes before rescheduling.
    pub fn invalidate_local_dir(&mut self, dir: &Path) -> Vec<Arc<RenderImage>> {
        let matches = |location: &PageLocation| matches!(location, PageLocation::LocalFile { path } if Path::new(path).starts_with(dir));
        let local_key = |key: &str| {
            key.strip_prefix("thumb/")
                .unwrap_or(key)
                .strip_prefix("local/")
                .is_some_and(|path| Path::new(path).starts_with(dir))
        };
        let tiles = self.unmount_matching(matches);
        self.main_dirty = true;
        self.invalidated.extend(
            self.loading
                .keys()
                .filter(|(_, location)| matches(location))
                .cloned(),
        );
        self.pipeline.pages.invalidate_where(local_key);
        self.pipeline.covers.invalidate_where(local_key);
        tiles
    }

    pub fn invalidate_source(&mut self, id: &koma_core::SourceId, cx: &mut App) {
        self.pipeline_gen += 1;
        self.main_dirty = true;
        let tiles = self.unmount_matching(|location| {
            matches!(location, PageLocation::RemoteUrl { source_id, .. } if source_id == id)
        });
        for tile in tiles {
            cx.drop_image(tile, None);
        }
    }

    fn unmount_matching(
        &mut self,
        matches: impl Fn(&PageLocation) -> bool,
    ) -> Vec<Arc<RenderImage>> {
        for ((_, location), job) in &self.loading {
            if matches(location) {
                job.token.cancel();
            }
        }
        self.pending.retain(|job| !matches(&job.key.1));
        self.prefetched.retain(|location| !matches(location));
        self.refill_thumbs |= self.thumb_mounted.keys().any(&matches);
        let mut tiles = Vec::new();
        for mounts in [&mut self.mounted, &mut self.thumb_mounted] {
            mounts.retain(|location, slot| {
                if !matches(location) {
                    return true;
                }
                if let Some(Ok(page)) = slot.take() {
                    tiles.extend(page.tiles);
                }
                false
            });
        }
        tiles
    }

    pub fn reset(&mut self, budget: u32, cx: &mut App) {
        self.set_sources(
            self.pipeline.reader.sources.clone(),
            self.pipeline.disk_cache.clone(),
            budget,
            cx,
        );
    }

    pub fn set_sources(
        &mut self,
        sources: Option<SourceManager>,
        disk_cache: Option<Arc<DiskCache>>,
        budget: u32,
        cx: &mut App,
    ) {
        for job in self.loading.values() {
            job.token.cancel();
        }
        let limits = self.pipeline.limits.clone();
        self.mount(Kind::Cover, &[], |tile| cx.drop_image(tile, None));
        self.mount(Kind::PageThumb(None), &[], |tile| cx.drop_image(tile, None));
        let retired_loads = self.retired_loads + self.loading.len();
        let generation = self.pipeline_gen + 1;
        *self = Self::with_limits(budget, sources, disk_cache, limits);
        self.pipeline_gen = generation;
        self.retired_loads = retired_loads;
    }

    pub fn get(&self, location: &PageLocation) -> Option<&Result<RenderedPage, String>> {
        self.mounted.get(location)?.as_ref()
    }

    pub fn retry_image(&mut self, location: &PageLocation) {
        if let Some(slot @ Some(Err(_))) = self.mounted.get_mut(location) {
            *slot = None;
            self.main_dirty = true;
        }
    }

    pub fn get_thumb(&self, location: &PageLocation) -> Option<&Result<RenderedPage, String>> {
        if matches!(self.kind, Kind::Page(_))
            && let Some(page @ Ok(_)) = self.get(location)
        {
            return Some(page);
        }
        self.thumb_mounted.get(location)?.as_ref()
    }

    fn shares_page_context(&self) -> bool {
        matches!((&self.kind, &self.thumb_kind), (Kind::Page(main), Kind::PageThumb(thumb)) if main == thumb)
    }

    pub fn mounted_remote(
        &self,
        location: &PageLocation,
        comic: &ComicId,
        chapter: &ChapterId,
    ) -> bool {
        matches!(&self.kind, Kind::Page(Some(context)) if &context.0 == comic && &context.1 == chapter)
            && self.mounted.contains_key(location)
    }

    pub fn pages(
        &mut self,
        context: Option<(ComicId, ChapterId)>,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        if self.reconcile_pages(context, mounted, prefetch, |tile| {
            cx.drop_image(tile, Some(window));
        }) {
            self.start_jobs(cx);
        }
    }

    fn reconcile_pages(
        &mut self,
        context: Option<(ComicId, ChapterId)>,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
        release: impl FnMut(Arc<RenderImage>),
    ) -> bool {
        let kind_matches = match (&self.kind, &context) {
            (Kind::Page(Some(active)), Some((comic, chapter))) => {
                &active.0 == comic && &active.1 == chapter
            }
            (Kind::Page(None), None) => true,
            _ => false,
        };
        if !self.main_dirty
            && kind_matches
            && self.last_mounted.len() == mounted.len()
            && self.last_prefetch.len() == prefetch.len()
            && mounted.iter().zip(&self.last_mounted).all(|(&a, b)| a == b)
            && prefetch
                .iter()
                .zip(&self.last_prefetch)
                .all(|(&a, b)| a == b)
        {
            self.refill_drawer();
            return !self.pending.is_empty();
        }
        if !self.thumb_order.is_empty() {
            let mounted_set: HashSet<&PageLocation> = mounted.iter().copied().collect();
            if self.mounted.keys().any(|key| !mounted_set.contains(key)) {
                // A previous full-size page may now need a dedicated thumbnail.
                self.refill_thumbs = true;
            }
        }
        let kind = Kind::Page(context.map(Arc::new));
        self.mount_window(kind.clone(), mounted, prefetch, release);
        self.enqueue(&kind, mounted, prefetch);
        self.last_mounted.clear();
        self.last_mounted.extend(mounted.iter().copied().cloned());
        self.last_prefetch.clear();
        self.last_prefetch.extend(prefetch.iter().copied().cloned());
        self.main_dirty = false;
        self.refill_drawer();
        true
    }

    fn has_missing_thumbs(&self) -> bool {
        self.thumb_order.iter().any(|target| {
            let covered_by_page = self.shares_page_context()
                && matches!(self.mounted.get(target), Some(None | Some(Ok(_))));
            !covered_by_page && self.thumb_mounted.get(target).is_none_or(Option::is_none)
        })
    }

    fn refill_drawer(&mut self) {
        if !std::mem::take(&mut self.refill_thumbs) || self.thumb_order.is_empty() {
            return;
        }
        if !self.has_missing_thumbs() {
            return;
        }
        let order = std::mem::take(&mut self.thumb_order);
        for target in &order {
            self.thumb_mounted.entry(target.clone()).or_default();
        }
        let targets = order.iter().collect::<Vec<_>>();
        self.enqueue(&self.thumb_kind.clone(), &targets, &[]);
        self.thumb_order = order;
    }

    pub fn thumbnails(
        &mut self,
        locations: &[&PageLocation],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        if !self.main_dirty
            && self.kind == Kind::Cover
            && self.last_prefetch.is_empty()
            && self.last_mounted.len() == locations.len()
            && locations
                .iter()
                .zip(&self.last_mounted)
                .all(|(&a, b)| a == b)
        {
            if !self.pending.is_empty() {
                self.start_jobs(cx);
            }
            return;
        }
        self.mount(Kind::Cover, locations, |tile| {
            cx.drop_image(tile, Some(window));
        });
        self.enqueue(&Kind::Cover, locations, &[]);
        self.last_mounted.clear();
        self.last_mounted.extend(locations.iter().copied().cloned());
        self.last_prefetch.clear();
        self.main_dirty = false;
        self.start_jobs(cx);
    }

    pub fn reader_thumbnails(
        &mut self,
        context: Option<(ComicId, ChapterId)>,
        locations: &[(&PageLocation, bool)],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        if self.reconcile_reader_thumbnails(context, locations, |tile| {
            cx.drop_image(tile, Some(window));
        }) {
            self.start_jobs(cx);
        }
    }

    fn reconcile_reader_thumbnails(
        &mut self,
        context: Option<(ComicId, ChapterId)>,
        locations: &[(&PageLocation, bool)],
        release: impl FnMut(Arc<RenderImage>),
    ) -> bool {
        if locations.is_empty() && self.thumb_mounted.is_empty() && self.thumb_order.is_empty() {
            return false;
        }
        self.thumb_visible = locations.iter().take_while(|(_, visible)| *visible).count();
        let targets = locations
            .iter()
            .map(|&(location, _)| location)
            .collect::<Vec<_>>();
        self.thumb_order = targets.iter().copied().cloned().collect();
        self.refill_thumbs = false;
        let kind = Kind::PageThumb(context.map(Arc::new));
        self.mount(kind.clone(), &targets, release);
        self.enqueue(&kind, &targets, &[]);
        true
    }

    fn mount(
        &mut self,
        kind: Kind,
        locations: &[&PageLocation],
        release: impl FnMut(Arc<RenderImage>),
    ) {
        self.mount_window(kind, locations, &[], release);
    }

    fn mount_window(
        &mut self,
        kind: Kind,
        locations: &[&PageLocation],
        prefetch: &[&PageLocation],
        mut release: impl FnMut(Arc<RenderImage>),
    ) {
        let thumbnails = matches!(kind, Kind::PageThumb(_));
        let (active_kind, mounts) = if thumbnails {
            (&mut self.thumb_kind, &mut self.thumb_mounted)
        } else {
            (&mut self.kind, &mut self.mounted)
        };
        let mut wanted: HashSet<_> = locations.iter().copied().collect();
        let prefetch_set: HashSet<_> = prefetch.iter().copied().collect();
        let retired = |(active, location): &JobKey| {
            matches!(active, Kind::PageThumb(_)) == thumbnails
                && (active != &kind
                    || !(wanted.contains(location) || prefetch_set.contains(location)))
        };
        self.pending.retain(|job| !retired(&job.key));
        for (key, job) in &self.loading {
            if retired(key) {
                job.token.cancel();
            } else if key.0 == kind {
                job.render
                    .store(wanted.contains(&key.1), AtomicOrdering::Relaxed);
            }
        }
        mounts.retain(|location, slot| {
            if *active_kind == kind && wanted.remove(location) {
                return true;
            }
            if let Some(Ok(page)) = slot.take() {
                // A page just left the screen. Don't download it again merely
                // because it now falls inside the speculative look-behind.
                if !thumbnails && page.source_bytes.is_some() {
                    self.prefetched.insert(location.clone());
                }
                for tile in page.tiles {
                    release(tile);
                }
            }
            false
        });
        if !thumbnails && *active_kind != kind {
            self.prefetched.clear();
        }
        *active_kind = kind;
        for location in wanted {
            mounts.insert(location.clone(), None);
        }
    }

    fn complete(
        &mut self,
        kind: Kind,
        location: PageLocation,
        result: Option<Result<RenderedPage, String>>,
    ) -> bool {
        let job = (kind, location);
        let was_cancelled = self
            .loading
            .remove(&job)
            .is_some_and(|active| active.token.is_cancelled());
        if was_cancelled && self.invalidated.remove(&job) {
            let cache = match job.0 {
                Kind::Cover | Kind::PageThumb(_) => &self.pipeline.covers,
                Kind::Page(_) => &self.pipeline.pages,
            };
            let stale_key = job.0.cache_key(&job.1, 0);
            cache.invalidate(&stale_key);
        }
        let (kind, location) = job;
        let mut updated = false;
        if !was_cancelled {
            let mounts = if self.kind == kind {
                Some(&mut self.mounted)
            } else if self.thumb_kind == kind {
                Some(&mut self.thumb_mounted)
            } else {
                None
            };
            if let Some(mounts) = mounts
                && let Some(slot) = mounts.get_mut(&location)
                && let Some(result) = result
            {
                if let Err(error) = &result {
                    match &location {
                        PageLocation::RemoteUrl { source_id, .. } => {
                            // Script errors can also embed the full signed URL.
                            eprintln!("Remote image load failed for source {}", source_id.0);
                        }
                        PageLocation::LocalFile { .. } => {
                            eprintln!("Loading local image: {error}");
                        }
                    }
                }
                let succeeded_page = matches!(kind, Kind::Page(_)) && result.is_ok();
                *slot = Some(result);
                updated = true;
                if succeeded_page && self.shares_page_context() {
                    let thumb_key = (self.thumb_kind.clone(), location.clone());
                    if let Some(active) = self.loading.get(&thumb_key) {
                        // Cancel any older in-flight thumbnail load so a stale failure
                        // cannot poison the drawer slot after the full page succeeded.
                        active.token.cancel();
                    }
                    self.pending.retain(|job| job.key != thumb_key);
                    if let Some(thumb @ Some(Err(_))) = self.thumb_mounted.get_mut(&location) {
                        // Clear an earlier transient drawer failure so once the full page
                        // leaves the canvas, drawer refill can display the warmed thumbnail.
                        *thumb = None;
                    }
                }
            }
        }
        if !updated && self.kind == kind && self.mounted.get(&location).is_some_and(Option::is_none)
        {
            // A cancelled load or late prefetch return lost its producer while
            // the slot is still visibly mounted. Reschedule it immediately.
            self.main_dirty = true;
            let key = (kind.clone(), location.clone());
            if !self.loading.contains_key(&key)
                && !self.pending.iter().any(|queued| queued.key == key)
            {
                let priority = if matches!(kind, Kind::Page(_)) {
                    Priority::ActivePage
                } else {
                    Priority::VisibleThumbOrCover
                };
                self.sequence += 1;
                self.pending.push(Job {
                    priority,
                    seq: self.sequence,
                    key,
                    render: true,
                });
            }
        }
        if !self.thumb_order.is_empty() && self.has_missing_thumbs() {
            self.refill_thumbs = true;
        }
        updated
    }

    // Reconcile just one lane (canvas/grid or drawer). Preserve FIFO sequence
    // when a queued location moves between prefetch and the visible set.
    fn enqueue(&mut self, kind: &Kind, mounted: &[&PageLocation], prefetch: &[&PageLocation]) {
        let thumbnails = matches!(kind, Kind::PageThumb(_));
        let same_lane = |other: &Kind| matches!(other, Kind::PageThumb(_)) == thumbnails;
        let mounts = if thumbnails {
            &self.thumb_mounted
        } else {
            if !self.prefetched.is_empty() {
                if prefetch.is_empty() {
                    self.prefetched.clear();
                } else {
                    let prefetch_set: HashSet<&PageLocation> = prefetch.iter().copied().collect();
                    self.prefetched
                        .retain(|location| prefetch_set.contains(location));
                }
            }
            &self.mounted
        };
        let mut previous = HashMap::new();
        self.pending.retain(|job| {
            if &job.key.0 == kind {
                previous.insert(job.key.1.clone(), job.seq);
            }
            !same_lane(&job.key.0)
        });
        let mut seen = HashSet::new();
        for (index, &location) in mounted.iter().chain(prefetch).enumerate() {
            let render = mounts.contains_key(location);
            if !seen.insert(location)
                || mounts.get(location).is_some_and(Option::is_some)
                || (!render && self.prefetched.contains(location))
                || (thumbnails
                    && self.shares_page_context()
                    && matches!(self.mounted.get(location), Some(None | Some(Ok(_)))))
            {
                continue;
            }
            let key = (kind.clone(), location.clone());
            let priority = if !render || (thumbnails && index >= self.thumb_visible) {
                Priority::Prefetch
            } else if matches!(kind, Kind::Page(_)) {
                Priority::ActivePage
            } else {
                Priority::VisibleThumbOrCover
            };
            if let Some(active) = self.loading.get(&key) {
                active
                    .speculative
                    .store(priority == Priority::Prefetch, AtomicOrdering::Relaxed);
                continue;
            }
            let seq = previous.get(location).copied().unwrap_or_else(|| {
                self.sequence += 1;
                self.sequence
            });
            self.pending.push(Job {
                priority,
                seq,
                key,
                render,
            });
        }
    }

    fn take_jobs(&mut self) -> Vec<Job> {
        const VIEW_LIMIT: usize = 4;
        const GLOBAL_LIMIT: usize = 12;
        if self.pending.is_empty() && self.loading.len() < VIEW_LIMIT {
            return Vec::new();
        }
        let mut active = 0;
        let mut thumbs = 0;
        let mut speculative = 0;
        let mut deferred = Vec::new();
        for ((kind, _), job) in &self.loading {
            if !job.token.is_cancelled() {
                active += 1;
                if job.speculative.load(AtomicOrdering::Relaxed) {
                    // Previously visible jobs can all move into overscan together.
                    if speculative == VIEW_LIMIT - 1 {
                        job.token.cancel();
                        active -= 1;
                        continue;
                    }
                    speculative += 1;
                }
                thumbs += usize::from(matches!(kind, Kind::PageThumb(_)));
            }
        }
        let mut jobs = Vec::new();
        while active < VIEW_LIMIT && self.loading.len() + self.retired_loads < GLOBAL_LIMIT {
            let Some(job) = self.pending.pop() else { break };
            let is_prefetch = job.priority == Priority::Prefetch;
            if is_prefetch
                && let PageLocation::RemoteUrl { source_id, .. } = &job.key.1
                && self
                    .pipeline
                    .reader
                    .sources
                    .as_ref()
                    .is_some_and(|manager| manager.is_source_rate_limited(source_id))
            {
                self.main_dirty = true;
                continue;
            }
            if (matches!(job.key.0, Kind::PageThumb(_)) && thumbs >= VIEW_LIMIT - 1)
                || (is_prefetch && speculative >= VIEW_LIMIT - 1)
            {
                deferred.push(job);
                continue;
            }
            speculative += usize::from(is_prefetch);
            if !job.render {
                self.prefetched.insert(job.key.1.clone());
            }
            thumbs += usize::from(matches!(job.key.0, Kind::PageThumb(_)));
            let started = ActiveJob::new(job.render);
            started
                .speculative
                .store(is_prefetch, AtomicOrdering::Relaxed);
            self.loading.insert(job.key.clone(), Arc::new(started));
            active += 1;
            jobs.push(job);
        }
        self.pending.extend(deferred);
        jobs
    }

    fn start_jobs(&mut self, cx: &mut Context<AppShell>) {
        for job in self.take_jobs() {
            let pipeline = self.pipeline.clone();
            let Some(active) = self.loading.get(&job.key).cloned() else {
                continue;
            };
            let (kind, location) = job.key;
            let task = cx.background_spawn(async move {
                let result = pipeline.load_job(&kind, &location, &active).await;
                (pipeline, kind, location, active, result)
            });
            cx.spawn(async move |shell, cx| {
                let (pipeline, kind, location, active, result) = task.await;
                if let Err(error) = shell.update(cx, |shell, cx| {
                    let mut changed = false;
                    let media = &mut shell.media;
                    if Arc::ptr_eq(&pipeline, &media.pipeline) {
                        if let Some(Err(error)) = &result
                            && matches!(kind, Kind::Page(_))
                            && kind == media.kind
                            && media.mounted.contains_key(&location)
                            && !active.token.is_cancelled()
                        {
                            shell.toast.show(format!("图片加载失败。{error}"), cx);
                            changed = true;
                        }
                        changed |= media.complete(kind, location, result);
                    } else {
                        media.retired_loads -= 1;
                        if !media.thumb_order.is_empty() && media.has_missing_thumbs() {
                            media.refill_thumbs = true;
                        }
                    }
                    media.refill_drawer();
                    media.start_jobs(cx);
                    if changed {
                        cx.notify();
                    }
                }) {
                    eprintln!("Updating media: {error}");
                }
            })
            .detach();
        }
    }
}
