//! Background I/O and decoding, plus a UI-owned window of GPUI textures.
use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
};

use gpui::{App, Div, ImageSource, ObjectFit, Pixels, RenderImage, Window, img, prelude::*};
use image::{Frame, RgbaImage};
use koma_core::{ChapterId, ComicId, FavoriteImageId, PageLocation};
use koma_imaging::{
    DecodedImage, ImageCache, ImagingError, ThumbnailSpec, decode_bgra8, decode_thumbnail_bgra8,
    resize_bgra8,
};
use koma_storage::{DiskCache, LocalPageReader, content_hash_hex, read_page_bytes};
use smallvec::smallvec;
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    sources::{LoadedSource, SourceManager},
    views::AppShell,
};

const MISSING_CONTEXT: &str = "缺少匹配的章节信息。";

#[derive(Default, Clone)]
pub struct PageReader {
    local: LocalPageReader,
    sources: Option<SourceManager>,
}

impl PageReader {
    fn remote(&self) -> Result<&SourceManager, String> {
        self.sources
            .as_ref()
            .ok_or_else(|| "漫画源尚未加载。".into())
    }

    pub fn read_page_bytes_any(
        &self,
        location: &PageLocation,
        context: Option<(&ComicId, &ChapterId)>,
    ) -> Result<Vec<u8>, String> {
        if let PageLocation::RemoteUrl { source_id, url } = location {
            let (comic, chapter) = context
                .filter(|(comic, _)| &comic.source_id == source_id)
                .ok_or(MISSING_CONTEXT)?;
            let manager = self.remote()?;
            manager.runtime.block_on(manager.fetch_image(
                source_id,
                url,
                Some(&comic.raw_id),
                Some(&chapter.0),
            ))
        } else {
            self.local
                .read_page_bytes(location)
                .map_err(|e| e.to_string())
        }
    }

    pub(crate) fn cover_bytes(&self, location: &PageLocation) -> Result<Vec<u8>, String> {
        if let PageLocation::RemoteUrl { source_id, url } = location {
            let manager = self.remote()?;
            manager
                .runtime
                .block_on(manager.fetch_image(source_id, url, None, None))
        } else {
            read_page_bytes(location).map_err(|e| e.to_string())
        }
    }
}

type Encoded = Result<Arc<[u8]>, String>;
type Flight = watch::Receiver<Option<Encoded>>;

#[derive(Default)]
struct Fetches(Mutex<HashMap<String, Weak<Flight>>>);

impl Fetches {
    // Only consumers hold strong references. Dropping the last receiver
    // interrupts the Tokio task even if it is still waiting for an I/O slot.
    fn subscribe(
        &self,
        key: String,
        runtime: &tokio::runtime::Handle,
        fetch: impl Future<Output = Result<Vec<u8>, String>> + Send + 'static,
    ) -> Arc<Flight> {
        let mut flights = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flights.retain(|_, flight| flight.strong_count() != 0);
        if let Some(active) = flights.get(&key).and_then(Weak::upgrade) {
            return active;
        }
        let (tx, rx) = watch::channel(None);
        let active = Arc::new(rx);
        flights.insert(key, Arc::downgrade(&active));
        runtime.spawn(async move {
            tokio::select! {
                biased;
                () = tx.closed() => {}
                result = fetch => { let _ = tx.send(Some(result.map(Arc::from))); }
            }
        });
        active
    }
}

async fn receive(flight: &Flight, token: &CancellationToken) -> Option<Encoded> {
    let mut receiver = flight.clone();
    tokio::select! {
        biased;
        () = token.cancelled() => None,
        result = receiver.wait_for(Option::is_some) => match result {
            Ok(bytes) => bytes.clone(),
            Err(error) => Some(Err(error.to_string())),
        }
    }
}

struct Pipeline {
    fetches: Fetches,
    disk_cache: Option<Arc<DiskCache>>,
    limits: Limits,
    reader: PageReader,
    pages: ImageCache,
    covers: ImageCache,
}

const TEXTURE_LIMIT: u32 = 16_384;

pub struct RenderedPage {
    pub source_bytes: Option<Arc<[u8]>>,
    pub content_id: Option<FavoriteImageId>,
    pub original_size: (u32, u32),
    pub width: u32,
    pub height: u32,
    pub tiles: Vec<Arc<RenderImage>>,
}

impl RenderedPage {
    pub fn paint(&self, frame: Div, height: Pixels) -> Div {
        frame
            .flex()
            .flex_col()
            .children(self.tiles.iter().map(|tile| {
                let fraction = tile.size(0).height.0 as f32 / self.height as f32;
                img(ImageSource::Render(tile.clone()))
                    .flex_none()
                    .w_full()
                    .h(height * fraction)
                    .object_fit(ObjectFit::Fill)
            }))
    }

    fn new(decoded: &DecodedImage) -> Result<Self, String> {
        let resized;
        let image = if decoded.width > TEXTURE_LIMIT {
            resized = resize_bgra8(
                decoded,
                ThumbnailSpec {
                    max_width: TEXTURE_LIMIT,
                    max_height: decoded.height,
                },
            )
            .map_err(|e| e.to_string())?;
            &resized
        } else {
            decoded
        };
        let (width, height) = (image.width, image.height);
        let stride = width as usize * 4;
        if width == 0
            || height == 0
            || stride.checked_mul(height as usize) != Some(image.byte_len())
        {
            return Err("页面尺寸无效".into());
        }
        let mut tiles = Vec::new();
        for rows in image.bgra8.chunks(stride * TEXTURE_LIMIT as usize) {
            // GPUI samples BGRA, despite the name of image's four-channel container.
            let pixels = RgbaImage::from_raw(width, (rows.len() / stride) as u32, rows.to_vec())
                .ok_or("页面尺寸无效")?;
            tiles.push(Arc::new(RenderImage::new(smallvec![Frame::new(pixels)])));
        }
        Ok(Self {
            source_bytes: None,
            content_id: None,
            original_size: (decoded.width, decoded.height),
            width,
            height,
            tiles,
        })
    }
}

#[derive(Clone)]
struct Limits {
    io: Arc<Semaphore>,
    cpu: Arc<Semaphore>,
}

impl Default for Limits {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        Self {
            io: Arc::new(Semaphore::new(6)),
            cpu: Arc::new(Semaphore::new(cores.clamp(2, 6))),
        }
    }
}

// The semaphores live for the lifetime of the window and are never closed.
async fn acquire<'a>(
    permits: &'a Semaphore,
    token: &CancellationToken,
) -> Option<SemaphorePermit<'a>> {
    if token.is_cancelled() {
        return None;
    }
    let permit = tokio::select! {
        biased;
        () = token.cancelled() => return None,
        result = permits.acquire() => result.ok()?,
    };
    (!token.is_cancelled()).then_some(permit)
}

impl Pipeline {
    fn remote_fetch(
        &self,
        kind: &Kind,
        location: &PageLocation,
        loaded: Option<&LoadedSource>,
    ) -> Result<Arc<Flight>, String> {
        let PageLocation::RemoteUrl { url, .. } = location else {
            return Err(MISSING_CONTEXT.into());
        };
        let loaded = loaded.ok_or("漫画源尚未加载。")?;
        let key = kind
            .disk_key(location, loaded.epoch)
            .ok_or(MISSING_CONTEXT)?;
        let context = match kind {
            Kind::Cover => None,
            Kind::Page(pair) | Kind::PageThumb(pair) => pair.clone(),
        };
        let source = loaded.source.clone();
        let io = self.limits.io.clone();
        let url = url.clone();
        let runtime = self.reader.remote()?.runtime.handle();
        Ok(self.fetches.subscribe(key, runtime, async move {
            let comic = context.as_ref().map(|pair| pair.0.raw_id.as_str());
            let chapter = context.as_ref().map(|pair| pair.1.0.as_str());
            let _permit = io.acquire().await.map_err(|e| e.to_string())?;
            source
                .fetch_image(&url, comic, chapter)
                .await
                .map_err(|e| e.to_string())
        }))
    }

    /// Covers have a distinct source hook. Page previews share the full page's encoded bytes.
    async fn decode(
        &self,
        kind: &Kind,
        location: &PageLocation,
        epoch: i64,
        loaded: Option<&LoadedSource>,
        token: &CancellationToken,
    ) -> Option<Result<(DecodedImage, Arc<[u8]>), String>> {
        let decode = |bytes: &[u8]| match kind {
            Kind::Page(_) => decode_bgra8(bytes),
            _ => decode_thumbnail_bgra8(bytes, ThumbnailSpec::COVER_GRID),
        };
        let disk = self.disk_cache.as_ref().and_then(|cache| {
            let generation = cache.generation();
            kind.disk_key(location, epoch)
                .map(|key| (cache, generation, key))
        });
        if let Some((cache, _, key)) = &disk
            && let Some(bytes) = cache.get(key)
        {
            let _permit = acquire(&self.limits.cpu, token).await?;
            match decode(&bytes) {
                Ok(image) => return Some(Ok((image, bytes.into()))),
                Err(error) => eprintln!("Invalid cached image, retrying download: {error}"),
            }
        }
        let flight;
        let bytes = if matches!(location, PageLocation::RemoteUrl { .. }) {
            flight = match self.remote_fetch(kind, location, loaded) {
                Ok(active) => active,
                Err(error) => return Some(Err(error)),
            };
            receive(&flight, token).await?
        } else {
            let _permit = acquire(&self.limits.io, token).await?;
            match kind {
                Kind::Cover => self.reader.cover_bytes(location),
                _ => self.reader.read_page_bytes_any(location, None),
            }
            .map(Arc::from)
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => return Some(Err(error)),
        };
        let image = {
            let _permit = acquire(&self.limits.cpu, token).await?;
            match decode(&bytes) {
                Ok(image) => image,
                Err(error) => return Some(Err(error.to_string())),
            }
        };
        if token.is_cancelled() {
            return None;
        }
        if let Some((cache, generation, key)) = disk
            && let Err(error) = cache.put_if_generation(generation, &key, &bytes)
        {
            eprintln!("Writing image cache: {error}");
        }
        Some(Ok((image, bytes)))
    }

    #[cfg(test)]
    fn load(&self, kind: &Kind, location: &PageLocation, render: bool) -> LoadResult {
        gpui::block_on(self.load_job(kind, location, &ActiveJob::new(render)))
    }

    async fn load_job(&self, kind: &Kind, location: &PageLocation, job: &ActiveJob) -> LoadResult {
        let token = &job.token;
        if token.is_cancelled() {
            return None;
        }
        // A disk-only hit is possible before a source loads. Never look up
        // a second runtime on a miss under the first snapshot's cache key.
        let (loaded, epoch) = match (&self.reader.sources, location) {
            (Some(manager), PageLocation::RemoteUrl { source_id, .. }) => {
                match manager.source_and_epoch(source_id) {
                    Ok(loaded) => {
                        let epoch = loaded.epoch;
                        (Some(loaded), epoch)
                    }
                    Err(_) => (None, manager.cache_generation(source_id)),
                }
            }
            _ => (None, 0),
        };
        let key = kind.cache_key(location, epoch);
        let mut content_id = None;
        let mut source_bytes = None;
        let image = match kind {
            Kind::Page(_) if matches!(location, PageLocation::RemoteUrl { .. }) => {
                let (pixels, bytes) = if let Some(pair) = self.pages.get_with_source(&key) {
                    pair
                } else {
                    let (image, bytes) = match self
                        .decode(kind, location, epoch, loaded.as_ref(), token)
                        .await?
                    {
                        Ok(pair) => pair,
                        Err(error) => return job.should_render().then_some(Err(error)),
                    };
                    if token.is_cancelled() {
                        return None;
                    }
                    let pixels = Arc::new(image);
                    self.pages
                        .insert_with_source(key, pixels.clone(), bytes.clone());
                    (pixels, bytes)
                };
                source_bytes = Some(bytes);
                pixels
            }
            Kind::Page(_) => {
                // A local page's content ID is stored with its pixels. Preserve
                // Moka's synchronous same-key coalescing on this path.
                let decoded = self.pages.get_or_try_insert_with_id(key, || {
                    let cancelled = || ImagingError::DecodeFailed("cancelled".into());
                    let bytes = {
                        let _permit = gpui::block_on(acquire(&self.limits.io, token))
                            .ok_or_else(cancelled)?;
                        self.reader
                            .read_page_bytes_any(location, None)
                            .map_err(ImagingError::DecodeFailed)?
                    };
                    let _permit =
                        gpui::block_on(acquire(&self.limits.cpu, token)).ok_or_else(cancelled)?;
                    let image = decode_bgra8(&bytes)?;
                    if token.is_cancelled() {
                        return Err(cancelled());
                    }
                    Ok((image, Some(content_hash_hex(&bytes))))
                });
                let (image, hash) = match decoded {
                    Ok(pair) => pair,
                    Err(error) => {
                        return (job.should_render() && !token.is_cancelled())
                            .then(|| Err(error.to_string()));
                    }
                };
                content_id = hash.map(FavoriteImageId);
                image
            }
            Kind::Cover | Kind::PageThumb(_) => {
                if let Some(image) = self.covers.get(&key) {
                    image
                } else {
                    let decoded = if let Kind::PageThumb(context) = kind
                        && let Some(image) = self
                            .pages
                            .get(&Kind::Page(context.clone()).cache_key(location, epoch))
                    {
                        let _permit = acquire(&self.limits.cpu, token).await?;
                        resize_bgra8(&image, ThumbnailSpec::COVER_GRID).map_err(|e| e.to_string())
                    } else {
                        self.decode(kind, location, epoch, loaded.as_ref(), token)
                            .await?
                            .map(|(image, _)| image)
                    };
                    if token.is_cancelled() {
                        return None;
                    }
                    let image = match decoded {
                        Ok(image) => Arc::new(image),
                        Err(error) => return job.should_render().then_some(Err(error)),
                    };
                    self.covers.insert(key, image.clone());
                    image
                }
            }
        };
        if !job.should_render() {
            return None;
        }
        let _permit = acquire(&self.limits.cpu, token).await?;
        if let (Kind::Page(context), Some(bytes)) = (kind, &source_bytes) {
            let thumb_key = Kind::PageThumb(context.clone()).cache_key(location, epoch);
            if self.covers.get(&thumb_key).is_none()
                && let Ok(thumb) = resize_bgra8(&image, ThumbnailSpec::COVER_GRID)
            {
                self.covers.insert(thumb_key, Arc::new(thumb));
            }
            content_id = Some(FavoriteImageId(content_hash_hex(bytes)));
        }
        if token.is_cancelled() {
            return None;
        }
        Some(RenderedPage::new(&image).map(|mut page| {
            page.content_id = content_id;
            page.source_bytes = source_bytes;
            page
        }))
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Kind {
    Cover,
    Page(Option<Arc<(ComicId, ChapterId)>>),
    PageThumb(Option<Arc<(ComicId, ChapterId)>>),
}

impl Kind {
    fn disk_key(&self, location: &PageLocation, epoch: i64) -> Option<String> {
        let PageLocation::RemoteUrl { source_id, url } = location else {
            return None;
        };
        // Length prefixes disambiguate slashes in source-specific IDs.
        let id = &source_id.0;
        match self {
            Self::Cover => Some(format!("cover/{epoch}/{}:{id}/{url}", id.len())),
            Self::Page(Some(context)) | Self::PageThumb(Some(context))
                if &context.0.source_id == source_id =>
            {
                let comic = &context.0.raw_id;
                let chapter = &context.1.0;
                Some(format!(
                    "page/{epoch}/{}:{id}/{}:{comic}/{}:{chapter}/{url}",
                    id.len(),
                    comic.len(),
                    chapter.len()
                ))
            }
            _ => None,
        }
    }

    fn cache_key(&self, location: &PageLocation, epoch: i64) -> String {
        match location {
            PageLocation::LocalFile { path } if matches!(self, Self::PageThumb(_)) => {
                format!("thumb/local/{path}")
            }
            PageLocation::LocalFile { path } => format!("local/{path}"),
            PageLocation::RemoteUrl { .. } => format!("{epoch}/{self:?}/{location:?}"),
            PageLocation::ArchiveEntry { .. } => format!("{self:?}/{location:?}"),
        }
    }
}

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
            pipeline: Arc::new(Pipeline {
                fetches: Fetches::default(),
                disk_cache,
                limits,
                reader: PageReader {
                    local: LocalPageReader::new(),
                    sources,
                },
                pages: ImageCache::with_budget_mib(budget),
                covers: ImageCache::with_budget_mib(64),
            }),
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
        if !self.thumb_order.is_empty() && self.mounted.keys().any(|key| !mounted.contains(&key)) {
            // A previous full-size page may now need a dedicated thumbnail.
            self.refill_thumbs = true;
        }
        let kind = Kind::Page(context.map(Arc::new));
        self.mount_window(kind.clone(), mounted, prefetch, |tile| {
            cx.drop_image(tile, Some(window));
        });
        self.enqueue(&kind, mounted, prefetch);
        self.refill_drawer();
        self.start_jobs(cx);
    }

    fn refill_drawer(&mut self) {
        if !std::mem::take(&mut self.refill_thumbs) || self.thumb_order.is_empty() {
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
        self.mount(Kind::Cover, locations, |tile| {
            cx.drop_image(tile, Some(window));
        });
        self.enqueue(&Kind::Cover, locations, &[]);
        self.start_jobs(cx);
    }

    pub fn reader_thumbnails(
        &mut self,
        context: Option<(ComicId, ChapterId)>,
        locations: &[(&PageLocation, bool)],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        if locations.is_empty() && self.thumb_mounted.is_empty() && self.thumb_order.is_empty() {
            return;
        }
        self.thumb_visible = locations.iter().take_while(|(_, visible)| *visible).count();
        let targets = locations
            .iter()
            .map(|&(location, _)| location)
            .collect::<Vec<_>>();
        self.thumb_order = targets.iter().copied().cloned().collect();
        self.refill_thumbs = false;
        let kind = Kind::PageThumb(context.map(Arc::new));
        self.mount(kind.clone(), &targets, |tile| {
            cx.drop_image(tile, Some(window));
        });
        self.enqueue(&kind, &targets, &[]);
        self.start_jobs(cx);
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
        let retired = |(active, location): &JobKey| {
            matches!(active, Kind::PageThumb(_)) == thumbnails
                && (active != &kind || !(wanted.contains(location) || prefetch.contains(&location)))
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
    ) {
        self.refill_thumbs = !self.thumb_order.is_empty();
        let job = (kind, location);
        if self
            .loading
            .remove(&job)
            .is_some_and(|active| active.token.is_cancelled())
        {
            if self.invalidated.remove(&job) {
                let cache = match job.0 {
                    Kind::Cover | Kind::PageThumb(_) => &self.pipeline.covers,
                    Kind::Page(_) => &self.pipeline.pages,
                };
                let stale_key = job.0.cache_key(&job.1, 0);
                cache.invalidate_where(|key| key == stale_key);
            }
            return;
        }
        let (kind, location) = job;
        let mounts = if self.kind == kind {
            &mut self.mounted
        } else if self.thumb_kind == kind {
            &mut self.thumb_mounted
        } else {
            return;
        };
        if let Some(slot) = mounts.get_mut(&location)
            && let Some(result) = result
        {
            if let Err(error) = &result {
                match &location {
                    PageLocation::RemoteUrl { source_id, .. } => {
                        // Script errors can also embed the full signed URL.
                        eprintln!("Remote image load failed for source {}", source_id.0);
                    }
                    _ => eprintln!("Loading local image: {error}"),
                }
            }
            *slot = Some(result);
        }
    }

    // Reconcile just one lane (canvas/grid or drawer). Preserve FIFO sequence
    // when a queued location moves between prefetch and the visible set.
    fn enqueue(&mut self, kind: &Kind, mounted: &[&PageLocation], prefetch: &[&PageLocation]) {
        let thumbnails = matches!(kind, Kind::PageThumb(_));
        let same_lane = |other: &Kind| matches!(other, Kind::PageThumb(_)) == thumbnails;
        let mounts = if thumbnails {
            &self.thumb_mounted
        } else {
            self.prefetched
                .retain(|location| prefetch.contains(&location));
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
                    let media = &mut shell.media;
                    if Arc::ptr_eq(&pipeline, &media.pipeline) {
                        if let Some(Err(error)) = &result
                            && matches!(kind, Kind::Page(_))
                            && kind == media.kind
                            && media.mounted.contains_key(&location)
                            && !active.token.is_cancelled()
                        {
                            shell.toast.show(format!("图片加载失败。{error}"), cx);
                        }
                        media.complete(kind, location, result);
                    } else {
                        media.retired_loads -= 1;
                        media.refill_thumbs = !media.thumb_order.is_empty();
                    }
                    cx.notify();
                }) {
                    eprintln!("Updating media: {error}");
                }
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl MediaWindow {
        fn schedule(
            &mut self,
            kind: &Kind,
            mounted: &[&PageLocation],
            prefetch: &[&PageLocation],
        ) -> Vec<(PageLocation, bool)> {
            self.enqueue(kind, mounted, prefetch);
            self.take_jobs()
                .into_iter()
                .map(|job| (job.key.1, job.render))
                .collect()
        }

        fn next_thumbnail_jobs(&mut self) -> Vec<(PageLocation, bool)> {
            self.refill_drawer();
            self.take_jobs()
                .into_iter()
                .map(|job| (job.key.1, job.render))
                .collect()
        }
    }

    fn remote_kind(chapter: &str) -> Kind {
        Kind::Page(Some(Arc::new((
            ComicId {
                source_id: koma_core::SourceId("demo".into()),
                raw_id: "book".into(),
            },
            ChapterId(chapter.into()),
        ))))
    }

    #[test]
    fn source_cooldown_skips_only_remote_prefetch() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = tempfile::tempdir()?;
        let db = koma_storage::LibraryDb::open(dir.path().join("db"), dir.path().join("images"))?;
        let mut manager = SourceManager::new(db, &dir.path().join("sources"))?;
        let listener = manager
            .runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        manager.use_loopback(listener.local_addr()?)?;
        let server = manager.runtime.spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n")
                .await
        });
        let script = dir.path().join("demo.js");
        std::fs::write(
            &script,
            r#"class Demo extends ComicSource {
            key="demo"
            name="Demo"
            version="1"
            async init() {
                const result = await Network.get("https://demo/");
                if (result.status !== 429) throw "expected 429";
            }
        }"#,
        )?;
        manager.change(crate::sources::Change::Import(script), 1, &HashSet::new())?;
        manager.runtime.block_on(server)??;
        let id = koma_core::SourceId("demo".into());
        assert!(manager.is_source_rate_limited(&id));
        let mut media = MediaWindow::new(16, Some(manager), None);
        let [visible, speculative] = ["visible", "later"].map(|url| PageLocation::RemoteUrl {
            source_id: id.clone(),
            url: url.into(),
        });
        let local = PageLocation::LocalFile {
            path: "local.png".into(),
        };
        let page = remote_kind("chapter");
        media.mount_window(page.clone(), &[&visible], &[&speculative, &local], drop);
        assert_eq!(
            media.schedule(&page, &[&visible], &[&speculative, &local]),
            [(visible, true), (local, false)]
        );
        assert!(!media.prefetched.contains(&speculative));
        Ok(())
    }

    #[test]
    fn queue_promotes_pages_and_dispatches_visible_thumbnails_before_prefetch() {
        let mut media = MediaWindow::new(16, None, None);
        let [older, promoted, visible, overscan] = ["older", "page", "visible", "overscan"]
            .map(|path| PageLocation::LocalFile { path: path.into() });
        let page = Kind::Page(None);
        let thumb = Kind::PageThumb(None);
        media.mount_window(page.clone(), &[], &[&older, &promoted], drop);
        media.enqueue(&page, &[], &[&older, &promoted]);
        media.mount(thumb.clone(), &[&visible, &overscan], drop);
        media.thumb_visible = 1;
        media.enqueue(&thumb, &[&visible, &overscan], &[]);
        assert_eq!(
            media.pending.peek().map(|j| j.priority),
            Some(Priority::VisibleThumbOrCover)
        );
        media.mount_window(page.clone(), &[&promoted], &[&older], drop);
        media.enqueue(&page, &[&promoted], &[&older]);
        let jobs = media.take_jobs();
        assert_eq!(jobs.len(), 4);
        assert_eq!(jobs[0].priority, Priority::ActivePage);
        assert_eq!(jobs[0].key.1, promoted);
        assert!(jobs[0].render);
        assert_eq!(jobs[1].key.1, visible);
        assert_eq!(jobs[2].key.1, older);
        assert!(!jobs[2].render);
        assert_eq!(jobs[3].key.1, overscan);
        assert!(jobs[3].render);
        assert_eq!(jobs[3].priority, Priority::Prefetch);
        let active = media.loading[&(page.clone(), older.clone())].clone();
        assert!(!active.should_render());
        media.mount(page.clone(), &[&older], drop);
        media.enqueue(&page, &[&older], &[]);
        assert!(active.should_render() && !active.token.is_cancelled());
        assert!(media.pending.is_empty());
    }

    #[test]
    fn saturated_drawer_defers_head_and_prefetch_reserves_visible_slot() {
        let mut media = MediaWindow::new(16, None, None);
        let locations =
            ["a", "b", "c", "d", "e"].map(|path| PageLocation::LocalFile { path: path.into() });
        let targets = locations.iter().collect::<Vec<_>>();
        let thumb = Kind::PageThumb(None);
        let page = Kind::Page(None);
        media.thumb_visible = 4;
        media.mount(thumb.clone(), &targets[..4], drop);
        media.enqueue(&thumb, &targets[..4], &[]);
        media.enqueue(&page, &[], &targets[4..]);
        let jobs = media.take_jobs();
        assert_eq!(jobs.len(), 4);
        assert_eq!(jobs[3].key.1, locations[4]);
        assert_eq!(media.pending.len(), 1);

        let mut media = MediaWindow::new(16, None, None);
        media.mount_window(page.clone(), &[], &targets[..4], drop);
        assert_eq!(media.schedule(&page, &[], &targets[..4]).len(), 3);
        media.mount_window(page.clone(), &targets[4..], &targets[..4], drop);
        assert_eq!(
            media.schedule(&page, &targets[4..], &targets[..4]),
            [(locations[4].clone(), true)]
        );
    }

    #[tokio::test]
    async fn page_and_drawer_share_one_download_until_last_consumer_leaves() -> anyhow::Result<()> {
        let fetches = Fetches::default();
        let page = remote_kind("chapter");
        let Kind::Page(context) = &page else {
            unreachable!()
        };
        let thumb = Kind::PageThumb(context.clone());
        let location = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/page".into(),
        };
        let runtime = tokio::runtime::Handle::current();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let subscribe = |kind: &Kind| {
            let calls = calls.clone();
            let key = kind
                .disk_key(&location, 7)
                .ok_or_else(|| anyhow::anyhow!("missing key"))?;
            anyhow::Ok(fetches.subscribe(key, &runtime, async move {
                calls.fetch_add(1, AtomicOrdering::Relaxed);
                Ok(vec![1, 2, 3])
            }))
        };
        let first = subscribe(&page)?;
        let second = subscribe(&thumb)?;
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert_eq!(
            receive(&second, &CancellationToken::new()).await,
            Some(Ok(Arc::from([1, 2, 3])))
        );
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn unmount_cancels_fetch_and_releases_io_without_waiting_for_server() {
        let mut media = MediaWindow::new(16, None, None);
        let thumb = Kind::PageThumb(None);
        let pages = ["one", "two", "three", "four"]
            .map(|path| PageLocation::LocalFile { path: path.into() });
        let targets = pages.iter().collect::<Vec<_>>();
        media.mount(thumb.clone(), &targets, drop);
        media.enqueue(&thumb, &targets, &[]);
        assert_eq!(media.take_jobs().len(), 3);
        assert_eq!(media.pending.len(), 1);
        let active = media.loading[&(thumb.clone(), pages[0].clone())].clone();
        let io = media.pipeline.limits.io.clone();
        let permits = io.clone();
        let flight = media.pipeline.fetches.subscribe(
            "one".into(),
            &tokio::runtime::Handle::current(),
            async move {
                let _permit = permits.acquire().await.map_err(|e| e.to_string())?;
                std::future::pending().await
            },
        );
        {
            let fetch = receive(&flight, &active.token);
            tokio::pin!(fetch);
            tokio::select! {
                biased;
                _ = &mut fetch => panic!("fetch completed before cancellation"),
                () = std::future::ready(()) => {}
            }
            tokio::task::yield_now().await;
            assert_eq!(io.available_permits(), 5);
            media.mount(thumb.clone(), &[], drop);
            assert!(active.token.is_cancelled());
            assert!(media.pending.is_empty());
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(1), fetch).await,
                Ok(None)
            ));
        }
        drop(flight);
        tokio::task::yield_now().await;
        assert_eq!(io.available_permits(), 6);
        media.mount(thumb.clone(), &[&pages[0]], drop);
        media.complete(
            thumb,
            pages[0].clone(),
            Some(RenderedPage::new(&sample_image())),
        );
        assert!(media.get_thumb(&pages[0]).is_none());
    }

    #[tokio::test]
    async fn cancelled_cpu_waiter_never_decodes_or_populates_cache() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cover.png");
        RgbaImage::new(2, 2).save(&path)?;
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let mut media = MediaWindow::new(16, None, None);
        media.mount(Kind::Cover, &[&location], drop);
        media.enqueue(&Kind::Cover, &[&location], &[]);
        assert_eq!(media.take_jobs().len(), 1);
        let active = media.loading[&(Kind::Cover, location.clone())].clone();
        let pipeline = media.pipeline.clone();
        let limits = &pipeline.limits;
        let all_cpu = limits
            .cpu
            .acquire_many(limits.cpu.available_permits() as u32)
            .await?;
        let work = pipeline.load_job(&Kind::Cover, &location, &active);
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = &mut work => panic!("decoded without a CPU permit"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(limits.io.available_permits(), 6);
        media.mount(Kind::Cover, &[], drop);
        assert!(active.token.is_cancelled());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), work)
                .await?
                .is_none()
        );
        drop(all_cpu);
        assert!(
            pipeline
                .load_job(&Kind::Cover, &location, &active)
                .await
                .is_none()
        );
        assert_eq!(pipeline.covers.entry_count(), 0);
        Ok(())
    }

    #[test]
    fn stale_covers_and_chapters_do_not_occupy_visible_slots() {
        let mut media = MediaWindow::new(16, None, None);
        let locations = (0..5)
            .map(|i| PageLocation::RemoteUrl {
                source_id: koma_core::SourceId("demo".into()),
                url: format!("https://demo/{i}"),
            })
            .collect::<Vec<_>>();
        let mounted = locations.iter().collect::<Vec<_>>();
        // Reuse identical URLs across cover/image hooks and chapters.
        for kind in [Kind::Cover, remote_kind("one"), remote_kind("two")] {
            media.mount(kind.clone(), &mounted, drop);
            let jobs = media.schedule(&kind, &mounted, &[]);
            assert_eq!(jobs.len(), 4);
            assert!(jobs.iter().all(|(_, render)| *render));
            assert_eq!(media.schedule(&kind, &mounted, &[]), []);
        }
        assert_eq!(media.loading.len(), 12);
        let kind = remote_kind("three");
        media.mount(kind.clone(), &mounted, drop);
        assert_eq!(media.schedule(&kind, &mounted, &[]), []);
        media.complete(Kind::Cover, locations[0].clone(), Some(Err("stale".into())));
        assert!(media.get(&locations[0]).is_none());
        assert_eq!(
            media.schedule(&kind, &mounted, &[]),
            [(locations[0].clone(), true)]
        );
    }

    #[test]
    fn remote_prefetch_retains_bytes_across_unmount_and_back_navigation() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None, None);
        let kind = remote_kind("one");
        let location = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/page".into(),
        };
        let mut encoded = std::io::Cursor::new(Vec::new());
        RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let bytes: Arc<[u8]> = encoded.get_ref().clone().into();
        let weak = Arc::downgrade(&bytes);
        let key = kind.cache_key(&location, 0);
        media
            .pipeline
            .pages
            .insert_with_source(key, Arc::new(decode_bgra8(&bytes)?), bytes);
        media.mount(kind.clone(), &[&location], drop);
        let result = media.pipeline.load(&kind, &location, true);
        media.complete(kind.clone(), location.clone(), result);
        let Some(Ok(page)) = media.get(&location) else {
            anyhow::bail!("missing page")
        };
        assert_eq!(
            page.source_bytes.as_deref(),
            Some(encoded.get_ref().as_slice())
        );
        media.mount(kind.clone(), &[], drop);
        assert!(weak.upgrade().is_some());
        assert_eq!(media.schedule(&kind, &[], &[&location]), []);
        media.mount(kind.clone(), &[&location], drop);
        assert_eq!(
            media.schedule(&kind, &[&location], &[]),
            [(location.clone(), true)]
        );
        let Some(Ok(back)) = media.pipeline.load(&kind, &location, true) else {
            anyhow::bail!("back navigation required a source manager")
        };
        assert!(
            back.source_bytes
                .is_some_and(|bytes| weak.ptr_eq(&Arc::downgrade(&bytes)))
        );
        Ok(())
    }

    #[test]
    fn settings_change_invalidates_both_layers_for_only_one_source() -> anyhow::Result<()> {
        use koma_core::SourceStateStore;
        let dir = tempfile::tempdir()?;
        let db = koma_storage::LibraryDb::open(dir.path().join("db"), dir.path().join("gallery"))?;
        let manager = SourceManager::new(db.clone(), &dir.path().join("sources"))?;
        let disk = Arc::new(DiskCache::open(dir.path(), 4096)?);
        let media = MediaWindow::new(16, Some(manager), Some(disk.clone()));
        let mut encoded = std::io::Cursor::new(Vec::new());
        RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let locations = ["demo", "other"].map(|id| PageLocation::RemoteUrl {
            source_id: koma_core::SourceId(id.into()),
            url: "https://demo/shared".into(),
        });
        for location in &locations {
            let key = Kind::Cover
                .disk_key(location, 0)
                .ok_or_else(|| anyhow::anyhow!("missing key"))?;
            disk.put(&key, encoded.get_ref())?;
            assert!(matches!(
                media.pipeline.load(&Kind::Cover, location, true),
                Some(Ok(_))
            ));
        }
        db.save_setting("demo", "quality", &true.into())?;
        assert!(matches!(
            media.pipeline.load(&Kind::Cover, &locations[0], true),
            Some(Err(_))
        ));
        disk.clear()?;
        assert!(matches!(
            media.pipeline.load(&Kind::Cover, &locations[1], true),
            Some(Ok(_))
        ));
        Ok(())
    }

    #[test]
    fn disk_hits_warm_l1_for_pages_previews_and_covers_without_a_source() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let disk = Arc::new(DiskCache::open(dir.path(), 4096)?);
        let mut media = MediaWindow::new(16, None, Some(disk.clone()));
        let location = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/shared".into(),
        };
        let page = remote_kind("one");
        let Kind::Page(context) = &page else {
            unreachable!()
        };
        let thumb = Kind::PageThumb(context.clone());
        let mut encoded = std::io::Cursor::new(Vec::new());
        RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let key = page
            .disk_key(&location, 0)
            .ok_or_else(|| anyhow::anyhow!("missing page key"))?;
        assert_ne!(page.disk_key(&location, 1).as_ref(), Some(&key));
        assert_eq!(thumb.disk_key(&location, 0).as_ref(), Some(&key));
        assert_ne!(
            remote_kind("two").disk_key(&location, 0).as_ref(),
            Some(&key)
        );
        disk.put(&key, encoded.get_ref())?;
        assert!(matches!(
            media.pipeline.load(&Kind::Cover, &location, true),
            Some(Err(_))
        ));
        disk.put(
            &Kind::Cover
                .disk_key(&location, 0)
                .ok_or_else(|| anyhow::anyhow!("missing cover key"))?,
            encoded.get_ref(),
        )?;
        gpui_platform::headless().run(move |cx| {
            media.reset(16, cx);
            let pipeline = &media.pipeline;
            for kind in [&thumb, &Kind::Cover, &page] {
                assert!(matches!(pipeline.load(kind, &location, true), Some(Ok(_))));
            }
            assert!(disk.clear().is_ok());
            media.mount(page.clone(), &[], drop);
            media.mount(page.clone(), &[&location], drop);
            let Some(Ok(back)) = media.pipeline.load(&page, &location, true) else {
                panic!("L1 miss without disk or network")
            };
            assert_eq!(
                back.source_bytes.as_deref(),
                Some(encoded.get_ref().as_slice())
            );
            cx.quit();
        });
        Ok(())
    }

    fn sample_image() -> DecodedImage {
        DecodedImage {
            width: 1,
            height: 1,
            bgra8: vec![10, 20, 30, 255],
        }
    }

    #[test]
    fn stationary_drawer_refills_bounded_jobs_without_remounting() {
        let mut media = MediaWindow::new(16, None, None);
        let thumb = Kind::PageThumb(None);
        let pages = (0..9)
            .map(|i| PageLocation::LocalFile {
                path: format!("{i}.png"),
            })
            .collect::<Vec<_>>();
        let visible = pages.iter().collect::<Vec<_>>();
        media.mount(thumb.clone(), &visible, drop);
        media.thumb_order = pages.clone();
        let mut jobs = media.schedule(&thumb, &visible, &[]);
        assert_eq!(jobs.len(), 3);
        while let Some((location, _)) = jobs.pop() {
            media.complete(
                thumb.clone(),
                location,
                Some(RenderedPage::new(&sample_image())),
            );
            jobs.extend(media.next_thumbnail_jobs());
            assert_eq!(media.next_thumbnail_jobs(), []);
            assert!(jobs.len() <= 3);
        }
        assert!(
            pages
                .iter()
                .all(|p| matches!(media.get_thumb(p), Some(Ok(_))))
        );
    }

    #[test]
    fn drawer_reuses_canvas_and_releases_only_its_own_textures() -> Result<(), String> {
        let mut media = MediaWindow::new(16, None, None);
        let page = remote_kind("one");
        let Kind::Page(context) = &page else {
            unreachable!()
        };
        let thumb = Kind::PageThumb(context.clone());
        let urls = [0, 1, 2, 3, 4].map(|i| PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: format!("https://demo/{i}"),
        });
        let visible = urls.iter().collect::<Vec<_>>();
        media.mount(page.clone(), &visible[..1], drop);
        assert_eq!(media.schedule(&page, &visible[..1], &[]).len(), 1);
        media.mount(thumb.clone(), &visible, drop);
        // The pending canvas request takes one of the four slots.
        let jobs = media.schedule(&thumb, &visible, &[]);
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0], (urls[1].clone(), true));
        assert_eq!(media.loading.len(), 4);
        media.complete(
            page,
            urls[0].clone(),
            Some(RenderedPage::new(&sample_image())),
        );
        assert_eq!(media.schedule(&thumb, &visible, &[]), []);
        let main = media.get(&urls[0]).ok_or("missing canvas")?;
        assert!(std::ptr::eq(
            main,
            media.get_thumb(&urls[0]).ok_or("missing preview")?
        ));
        for location in &urls[1..4] {
            media.complete(
                thumb.clone(),
                location.clone(),
                Some(RenderedPage::new(&sample_image())),
            );
        }
        assert_eq!(
            media.schedule(&thumb, &visible, &[]),
            [(urls[4].clone(), true)]
        );
        let mut released = 0;
        media.mount(thumb.clone(), &visible[2..], |_| released += 1);
        assert_eq!(released, 1);
        media.mount(Kind::PageThumb(None), &[], |_| released += 1);
        assert_eq!(released, 3);
        media.complete(
            thumb,
            urls[4].clone(),
            Some(RenderedPage::new(&sample_image())),
        );
        assert!(media.thumb_mounted.is_empty());
        assert!(matches!(media.get(&urls[0]), Some(Ok(_))));
        Ok(())
    }

    #[test]
    fn changing_sources_retires_thumbnail_jobs_and_drops_both_sets_of_tiles() {
        gpui_platform::headless().run(|cx| {
            let mut media = MediaWindow::new(16, None, None);
            let locations = ["main", "preview", "loading"]
                .map(|path| PageLocation::LocalFile { path: path.into() });
            let main = Kind::Page(None);
            let thumb = Kind::PageThumb(None);
            media.mount(main.clone(), &[&locations[0]], drop);
            media.mount(thumb.clone(), &[&locations[1], &locations[2]], drop);
            let mut tiles = Vec::new();
            for (kind, location) in [(main, &locations[0]), (thumb.clone(), &locations[1])] {
                let Ok(page) = RenderedPage::new(&sample_image()) else {
                    panic!("invalid test image")
                };
                tiles.push(Arc::downgrade(&page.tiles[0]));
                media.complete(kind, location.clone(), Some(Ok(page)));
            }
            assert_eq!(media.schedule(&thumb, &[&locations[2]], &[]).len(), 1);
            let active = media.loading[&(thumb, locations[2].clone())].clone();
            media.set_sources(None, None, 16, cx);
            assert!(active.token.is_cancelled());
            assert!(tiles.iter().all(|tile| tile.upgrade().is_none()));
            assert!(media.mounted.is_empty() && media.thumb_mounted.is_empty());
            assert_eq!(media.retired_loads, 1);
            cx.quit();
        });
    }

    #[test]
    fn thumbnail_uses_page_prefetch_without_consuming_it_or_sharing_cover_hook() {
        let media = MediaWindow::new(16, None, None);
        let page = remote_kind("one");
        let Kind::Page(context) = &page else {
            unreachable!()
        };
        let thumb = Kind::PageThumb(context.clone());
        let url = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/same".into(),
        };
        let pipeline = &media.pipeline;
        pipeline
            .covers
            .insert(Kind::Cover.cache_key(&url, 0), Arc::new(sample_image()));
        // No source is installed. A cover hit must not satisfy an image request.
        assert!(matches!(pipeline.load(&thumb, &url, true), Some(Err(_))));
        pipeline.pages.insert_with_source(
            page.cache_key(&url, 0),
            Arc::new(DecodedImage {
                width: 720,
                height: 360,
                bgra8: vec![0; 720 * 360 * 4],
            }),
            Arc::from([42]),
        );
        let Some(Ok(preview)) = pipeline.load(&thumb, &url, true) else {
            panic!("missing thumbnail")
        };
        assert_eq!((preview.width, preview.height), (360, 180));
        assert!(preview.source_bytes.is_none());
        assert!(pipeline.covers.get(&thumb.cache_key(&url, 0)).is_some());
        let Some(Ok(full)) = pipeline.load(&page, &url, true) else {
            panic!("lost page prefetch")
        };
        assert_eq!((full.width, full.height), (720, 360));
        assert_eq!(full.source_bytes.as_deref(), Some([42].as_slice()));
    }

    #[test]
    fn preserves_bgra_bytes_and_rejects_short_buffers() -> Result<(), String> {
        let mut decoded = sample_image();
        let image = RenderedPage::new(&decoded)?;
        assert_eq!(image.tiles[0].as_bytes(0), Some(decoded.bgra8.as_slice()));
        decoded.width = 2;
        assert!(RenderedPage::new(&decoded).is_err());
        Ok(())
    }

    #[test]
    fn tall_pages_preserve_every_row_in_texture_sized_tiles() -> Result<(), String> {
        let decoded = DecodedImage {
            width: 4,
            height: 20_000,
            bgra8: (0..20_000_u32)
                .flat_map(|row| row.to_le_bytes().repeat(4))
                .collect(),
        };
        let page = RenderedPage::new(&decoded)?;
        assert_eq!((page.width, page.height), (4, 20_000));
        let mut height = 0;
        for tile in page.tiles {
            let size = tile.size(0);
            assert_eq!(size.width.0, 4);
            assert!((1..=16_384).contains(&size.height.0));
            let next = height + size.height.0 as usize;
            assert_eq!(
                tile.as_bytes(0),
                Some(&decoded.bgra8[height * 16..next * 16])
            );
            height = next;
        }
        assert_eq!(height, 20_000);
        let wide = RenderedPage::new(&DecodedImage {
            width: 20_000,
            height: 4,
            ..decoded
        })?;
        assert_eq!((wide.width, wide.height), (16_384, 3));
        Ok(())
    }

    #[test]
    fn replacement_invalidates_local_pixels_tiles_and_late_loads() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None, None);
        let dir = std::env::temp_dir().join(format!("koma-pixels-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("0001.png");
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let kind = Kind::Page(None);
        let write = |rgba| RgbaImage::from_pixel(1, 1, image::Rgba(rgba)).save(&path);
        write([255, 0, 0, 255])?;
        media.mount(kind.clone(), &[&location], drop);
        let first = media.pipeline.load(&kind, &location, true);
        media.complete(kind.clone(), location.clone(), first);
        assert!(matches!(media.get(&location), Some(Ok(_))));
        let thumb = Kind::PageThumb(None);
        let thumb_key = thumb.cache_key(&location, 0);
        media.mount(thumb.clone(), &[&location], drop);
        let preview = media.pipeline.load(&thumb, &location, true);
        media.complete(thumb.clone(), location.clone(), preview);
        assert!(matches!(
            media.thumb_mounted.get(&location),
            Some(Some(Ok(_)))
        ));
        assert!(media.pipeline.covers.get(&thumb_key).is_some());
        media.pipeline.load(&Kind::Cover, &location, false);
        let key = format!("local/{}", path.display());
        let old = media
            .pipeline
            .pages
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("missing pixels"))?;
        assert_eq!(old.bgra8, [0, 0, 255, 255]);
        assert!(media.pipeline.covers.get(&key).is_some());
        write([0, 0, 255, 255])?;
        assert_eq!(media.invalidate_local_dir(&dir).len(), 2);
        assert!(media.thumb_mounted.is_empty());
        assert!(media.pipeline.covers.get(&thumb_key).is_none());
        assert!(media.get(&location).is_none());
        assert!(media.pipeline.covers.get(&key).is_none());
        assert!(media.pipeline.pages.get(&key).is_none());
        media.mount(kind.clone(), &[&location], drop);
        assert_eq!(media.schedule(&kind, &[&location], &[]).len(), 1);
        let late = media.pipeline.load(&kind, &location, true);
        let new = media
            .pipeline
            .pages
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("missing updated pixels"))?;
        assert_ne!(old, new);
        assert_eq!(new.bgra8, [255, 0, 0, 255]);
        let other = PageLocation::LocalFile {
            path: dir.join("0002.png").to_string_lossy().into_owned(),
        };
        media.mount(thumb.clone(), &[&other], drop);
        assert_eq!(media.schedule(&thumb, &[&other], &[]).len(), 1);
        std::fs::remove_file(path)?;
        assert_eq!(media.invalidate_local_dir(&dir).len(), 0);
        let other_key = thumb.cache_key(&other, 0);
        media.pipeline.covers.insert(other_key.clone(), new.clone());
        media.complete(thumb, other, Some(RenderedPage::new(&new)));
        assert!(media.pipeline.covers.get(&other_key).is_none());
        media.mount(kind.clone(), &[&location], drop);
        media.pipeline.pages.insert(key.clone(), new);
        media.complete(kind.clone(), location.clone(), late);
        assert!(media.get(&location).is_none());
        assert!(media.pipeline.pages.get(&key).is_none());
        assert_eq!(media.schedule(&kind, &[&location], &[]).len(), 1);
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn prefetch_only_warms_cache_and_late_results_cannot_remount_pages() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None, None);
        let path = std::env::temp_dir().join(format!("koma-prefetch-{}.png", std::process::id()));
        RgbaImage::new(4, 4).save(&path)?;
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let result = media.pipeline.load(&Kind::Page(None), &location, false);
        std::fs::remove_file(path)?;
        assert!(result.is_none());
        assert_eq!(media.pipeline.pages.weighted_size(), 64);
        assert!(matches!(
            media.pipeline.load(&Kind::Page(None), &location, true),
            Some(Ok(RenderedPage {
                content_id: Some(_),
                ..
            }))
        ));
        media.complete(Kind::Page(None), location.clone(), result);
        assert!(media.mounted.is_empty());

        media.mount(Kind::Page(None), &[&location], drop);
        let result = media.pipeline.load(&Kind::Page(None), &location, true);
        media.complete(Kind::Page(None), location.clone(), result);
        assert!(matches!(media.get(&location), Some(Ok(_))));
        let mut released = 0;
        media.mount(Kind::Page(None), &[], |_| released += 1);
        assert_eq!(released, 1);
        assert!(media.mounted.is_empty());

        media.mount(Kind::Page(None), &[&location], drop);
        let result = media.pipeline.load(&Kind::Page(None), &location, true);
        assert!(matches!(result, Some(Ok(_))));
        media.mount(Kind::Page(None), &[], drop);
        media.complete(Kind::Page(None), location, result);
        assert!(media.mounted.is_empty());
        Ok(())
    }

    #[test]
    fn unmounted_remote_page_serves_cached_thumbnail_without_refetching() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None, None);
        let kind = remote_kind("one");
        let thumb = match &kind {
            Kind::Page(context) => Kind::PageThumb(context.clone()),
            _ => unreachable!(),
        };
        let location = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/page".into(),
        };
        let mut encoded = std::io::Cursor::new(Vec::new());
        RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let bytes: Arc<[u8]> = encoded.get_ref().clone().into();
        let expected_id = FavoriteImageId(content_hash_hex(&bytes));
        media.pipeline.pages.insert_with_source(
            kind.cache_key(&location, 0),
            Arc::new(decode_bgra8(&bytes)?),
            bytes,
        );
        media.mount(kind.clone(), &[&location], drop);
        let loaded = media.pipeline.load(&kind, &location, true);
        media.complete(kind.clone(), location.clone(), loaded);
        assert_eq!(
            media
                .get(&location)
                .and_then(|r| r.as_ref().ok())
                .and_then(|p| p.content_id.as_ref()),
            Some(&expected_id)
        );
        // Release the mounted texture while retaining the L1 page.
        media.mount(kind, &[], drop);
        assert!(media.get(&location).is_none());
        // No source manager is configured, so loading the thumbnail succeeds only via cache.
        media.mount(thumb.clone(), &[&location], drop);
        let preview = media.pipeline.load(&thumb, &location, true);
        media.complete(thumb, location.clone(), preview);
        assert!(matches!(media.get_thumb(&location), Some(Ok(_))));
        Ok(())
    }
}
