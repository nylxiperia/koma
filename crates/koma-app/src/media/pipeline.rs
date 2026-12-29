use super::{ActiveJob, LoadResult};
use crate::sources::{LoadedSource, SourceManager};
use gpui::{Div, ImageSource, ObjectFit, Pixels, RenderImage, img, prelude::*};
use image::{Frame, RgbaImage};
use koma_core::{ChapterId, ComicId, FavoriteImageId, PageLocation};
use koma_imaging::{
    DecodedImage, ImageCache, ThumbnailSpec, decode_bgra8, decode_thumbnail_bgra8, resize_bgra8,
};
use koma_storage::{DiskCache, LocalPageReader, content_hash_hex, read_page_bytes};
use smallvec::smallvec;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tokio_util::sync::CancellationToken;

const MISSING_CONTEXT: &str = "缺少匹配的章节信息。";

#[derive(Default, Clone)]
pub struct PageReader {
    local: LocalPageReader,
    pub(super) sources: Option<SourceManager>,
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
pub(super) struct Fetches(Mutex<HashMap<String, Weak<Flight>>>);

impl Fetches {
    // Only consumers hold strong references. Dropping the last receiver
    // interrupts the Tokio task even if it is still waiting for an I/O slot.
    pub(super) fn subscribe(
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

pub(super) async fn receive(flight: &Flight, token: &CancellationToken) -> Option<Encoded> {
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

pub(super) struct Pipeline {
    pub(super) fetches: Fetches,
    pub(super) disk_cache: Option<Arc<DiskCache>>,
    pub(super) limits: Limits,
    pub(super) reader: PageReader,
    pub(super) pages: ImageCache,
    pub(super) covers: ImageCache,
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

    pub(super) fn new(decoded: &DecodedImage) -> Result<Self, String> {
        let mut owned_resized = None;
        let image = if decoded.width > TEXTURE_LIMIT {
            owned_resized = Some(
                resize_bgra8(
                    decoded,
                    ThumbnailSpec {
                        max_width: TEXTURE_LIMIT,
                        max_height: decoded.height,
                    },
                )
                .map_err(|e| e.to_string())?,
            );
            owned_resized.as_ref().unwrap_or(decoded)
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
        let tiles = if height <= TEXTURE_LIMIT
            && let Some(resized) = owned_resized
        {
            // Move the freshly resized BGRA buffer without copying pixels again.
            let pixels = RgbaImage::from_raw(width, height, resized.bgra8).ok_or("页面尺寸无效")?;
            vec![Arc::new(RenderImage::new(smallvec![Frame::new(pixels)]))]
        } else {
            let mut tiles = Vec::new();
            for rows in image.bgra8.chunks(stride * TEXTURE_LIMIT as usize) {
                // GPUI samples BGRA, despite the name of image's four-channel container.
                let pixels =
                    RgbaImage::from_raw(width, (rows.len() / stride) as u32, rows.to_vec())
                        .ok_or("页面尺寸无效")?;
                tiles.push(Arc::new(RenderImage::new(smallvec![Frame::new(pixels)])));
            }
            tiles
        };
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
pub(super) struct Limits {
    pub(super) io: Arc<Semaphore>,
    pub(super) cpu: Arc<Semaphore>,
    pub(super) bg_writes: Arc<Semaphore>,
}

impl Default for Limits {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        Self {
            io: Arc::new(Semaphore::new(6)),
            cpu: Arc::new(Semaphore::new(cores.clamp(2, 6))),
            bg_writes: Arc::new(Semaphore::new(4)),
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
    pub(super) fn new(
        budget: u32,
        sources: Option<SourceManager>,
        disk_cache: Option<Arc<DiskCache>>,
        limits: Limits,
    ) -> Self {
        Self {
            fetches: Fetches::default(),
            disk_cache,
            limits,
            reader: PageReader {
                local: LocalPageReader::new(),
                sources,
            },
            pages: ImageCache::with_budget_mib(budget),
            covers: ImageCache::with_budget_mib(64),
        }
    }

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
        if let Some((cache, generation, key)) = disk {
            if let Ok(manager) = self.reader.remote() {
                // Bound background disk-cache writes so rapid browsing cannot accumulate
                // unbounded encoded buffers when disk I/O or SQLite commits are slow.
                if let Ok(permit) = self.limits.bg_writes.clone().try_acquire_owned() {
                    let cache = Arc::clone(cache);
                    let bytes = Arc::clone(&bytes);
                    manager.runtime.handle().spawn_blocking(move || {
                        let _permit = permit;
                        if let Err(error) = cache.put_if_generation(generation, &key, &bytes) {
                            eprintln!("Writing image cache: {error}");
                        }
                    });
                }
            } else if let Err(error) = cache.put_if_generation(generation, &key, &bytes) {
                eprintln!("Writing image cache: {error}");
            }
        }
        Some(Ok((image, bytes)))
    }

    #[cfg(test)]
    pub(super) fn load(&self, kind: &Kind, location: &PageLocation, render: bool) -> LoadResult {
        gpui::block_on(self.load_job(kind, location, &ActiveJob::new(render)))
    }

    pub(super) async fn load_job(
        &self,
        kind: &Kind,
        location: &PageLocation,
        job: &ActiveJob,
    ) -> LoadResult {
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
                let (pixels, bytes, hash) = if let Some(entry) = self.pages.get_with_source_id(&key)
                {
                    entry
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
                    let hash: Arc<str> = Arc::from(content_hash_hex(&bytes));
                    self.pages.insert_with_source_id(
                        key,
                        pixels.clone(),
                        bytes.clone(),
                        Some(hash.clone()),
                    );
                    (pixels, bytes, Some(hash))
                };
                content_id = Some(FavoriteImageId(
                    hash.map_or_else(|| content_hash_hex(&bytes), |h| h.to_string()),
                ));
                source_bytes = Some(bytes);
                pixels
            }
            Kind::Page(_) => {
                let (image, hash) = if let Some(entry) = self.pages.get_with_id(&key) {
                    entry
                } else {
                    let bytes = {
                        let _permit = acquire(&self.limits.io, token).await?;
                        match self.reader.read_page_bytes_any(location, None) {
                            Ok(bytes) => bytes,
                            Err(error) => {
                                return (job.should_render() && !token.is_cancelled())
                                    .then_some(Err(error));
                            }
                        }
                    };
                    let image = {
                        let _permit = acquire(&self.limits.cpu, token).await?;
                        match decode_bgra8(&bytes) {
                            Ok(image) => Arc::new(image),
                            Err(error) => {
                                return (job.should_render() && !token.is_cancelled())
                                    .then(|| Err(error.to_string()));
                            }
                        }
                    };
                    if token.is_cancelled() {
                        return None;
                    }
                    let hash = content_hash_hex(&bytes);
                    self.pages
                        .insert_with_id(key, Arc::clone(&image), Some(hash.clone()));
                    (image, Some(hash))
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
        if token.is_cancelled() {
            return None;
        }
        let rendered = RenderedPage::new(&image).map(|mut page| {
            page.content_id = content_id;
            page.source_bytes = source_bytes;
            page
        });
        if rendered.is_ok()
            && let Kind::Page(context) = kind
            && matches!(location, PageLocation::RemoteUrl { .. })
        {
            let thumb_key = Kind::PageThumb(context.clone()).cache_key(location, epoch);
            if self.covers.get(&thumb_key).is_none()
                && let Ok(manager) = self.reader.remote()
                && let Ok(permit) = self.limits.bg_writes.clone().try_acquire_owned()
            {
                let covers = self.covers.clone();
                let full = Arc::clone(&image);
                manager.runtime.handle().spawn_blocking(move || {
                    let _permit = permit;
                    if covers.get(&thumb_key).is_none()
                        && let Ok(thumb) = resize_bgra8(&full, ThumbnailSpec::COVER_GRID)
                    {
                        covers.insert(thumb_key, Arc::new(thumb));
                    }
                });
            }
        }
        Some(rendered)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Cover,
    Page(Option<Arc<(ComicId, ChapterId)>>),
    PageThumb(Option<Arc<(ComicId, ChapterId)>>),
}

impl Kind {
    pub(super) fn disk_key(&self, location: &PageLocation, epoch: i64) -> Option<String> {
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

    pub(super) fn cache_key(&self, location: &PageLocation, epoch: i64) -> String {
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
