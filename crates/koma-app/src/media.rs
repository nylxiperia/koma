//! Background I/O and decoding, plus a UI-owned window of GPUI textures.
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use gpui::{App, Div, ImageSource, ObjectFit, Pixels, RenderImage, Window, img, prelude::*};
use image::{Frame, RgbaImage};
use koma_core::{ChapterId, ComicId, PageLocation};
use koma_imaging::{
    DecodedImage, ImageCache, ImagingError, ThumbnailSpec, decode_bgra8, decode_thumbnail_bgra8,
    resize_bgra8,
};
use koma_storage::{LocalPageReader, read_page_bytes};
use smallvec::smallvec;

use crate::{sources::SourceManager, views::AppShell};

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
                .ok_or("缺少匹配的章节信息。")?;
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

struct Pipeline {
    reader: PageReader,
    pages: ImageCache,
    covers: ImageCache,
}

const TEXTURE_LIMIT: u32 = 16_384;

pub struct RenderedPage {
    pub source_bytes: Option<Arc<[u8]>>,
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
            original_size: (decoded.width, decoded.height),
            width,
            height,
            tiles,
        })
    }
}

impl Pipeline {
    fn load(
        &self,
        kind: &Kind,
        location: &PageLocation,
        render: bool,
    ) -> Option<Result<RenderedPage, String>> {
        let key = match location {
            PageLocation::LocalFile { path } => format!("local/{path}"),
            _ => format!("{kind:?}/{location:?}"),
        };
        if let Kind::Page(context) = kind
            && matches!(location, PageLocation::RemoteUrl { .. })
        {
            // A remote URL can return different bytes on every request. Transfer
            // a prefetched pair together, or decode the same bytes we retain.
            let fetch = || -> Result<_, String> {
                let bytes = self
                    .reader
                    .read_page_bytes_any(location, context.as_deref().map(|(c, h)| (c, h)))?;
                let image = decode_bgra8(&bytes).map_err(|e| e.to_string())?;
                Ok((Arc::new(image), Arc::<[u8]>::from(bytes)))
            };
            if !render {
                if self.pages.get(&key).is_none()
                    && let Ok((pixels, bytes)) = fetch()
                {
                    self.pages.insert_with_source(key, pixels, bytes);
                }
                return None;
            }
            let pair = self.pages.take_with_source(&key).map_or_else(fetch, Ok);
            return Some(pair.and_then(|(image, bytes)| {
                let mut page = RenderedPage::new(&image)?;
                page.source_bytes = Some(bytes);
                Ok(page)
            }));
        }
        let decoded = match kind {
            Kind::Cover => self.covers.get_or_try_insert_with(key, || {
                let bytes = self
                    .reader
                    .cover_bytes(location)
                    .map_err(ImagingError::DecodeFailed)?;
                decode_thumbnail_bgra8(&bytes, ThumbnailSpec::COVER_GRID)
            }),
            Kind::Page(context) => self.pages.get_or_try_insert_with(key, || {
                let bytes = self
                    .reader
                    .read_page_bytes_any(location, context.as_deref().map(|(c, h)| (c, h)))
                    .map_err(ImagingError::DecodeFailed)?;
                decode_bgra8(&bytes)
            }),
        };
        render.then(|| {
            decoded
                .map_err(|e| e.to_string())
                .and_then(|image| RenderedPage::new(&image))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Kind {
    Cover,
    Page(Option<Arc<(ComicId, ChapterId)>>),
}

/// Only the UI thread owns this map. Keep IDs stable across frames, and
/// explicitly release atlas entries when they leave the working set.
pub struct MediaWindow {
    pipeline: Arc<Pipeline>,
    kind: Kind,
    mounted: HashMap<PageLocation, Option<Result<RenderedPage, String>>>,
    loading: HashSet<(Kind, PageLocation)>,
    stale: HashSet<(Kind, PageLocation)>,
    retired_loads: usize,
    // Attempt each speculative load once per window, even on failure or eviction.
    prefetched: HashSet<PageLocation>,
}

impl MediaWindow {
    pub fn new(budget: u32, sources: Option<SourceManager>) -> Self {
        Self {
            pipeline: Arc::new(Pipeline {
                reader: PageReader {
                    local: LocalPageReader::new(),
                    sources,
                },
                pages: ImageCache::with_budget_mib(budget),
                covers: ImageCache::with_budget_mib(64),
            }),
            kind: Kind::Cover,
            mounted: HashMap::new(),
            loading: HashSet::new(),
            stale: HashSet::new(),
            retired_loads: 0,
            prefetched: HashSet::new(),
        }
    }

    pub fn page_reader(&self) -> PageReader {
        self.pipeline.reader.clone()
    }

    /// Return any mounted atlas entries to the UI for release. Keep in-flight
    /// loads counted, then evict their late cache writes before rescheduling.
    pub fn invalidate_local_dir(&mut self, dir: &Path) -> Vec<Arc<RenderImage>> {
        let matches = |location: &PageLocation| matches!(location, PageLocation::LocalFile { path } if Path::new(path).starts_with(dir));
        let local_key = |key: &str| {
            key.strip_prefix("local/")
                .is_some_and(|path| Path::new(path).starts_with(dir))
        };
        self.pipeline.pages.invalidate_where(local_key);
        self.pipeline.covers.invalidate_where(local_key);
        self.stale.extend(
            self.loading
                .iter()
                .filter(|(_, location)| matches(location))
                .cloned(),
        );
        self.prefetched.retain(|location| !matches(location));
        let mut tiles = Vec::new();
        self.mounted.retain(|location, slot| {
            if !matches(location) {
                return true;
            }
            if let Some(Ok(page)) = slot.take() {
                tiles.extend(page.tiles);
            }
            false
        });
        tiles
    }

    pub fn reset(&mut self, budget: u32, cx: &mut App) {
        self.set_sources(self.pipeline.reader.sources.clone(), budget, cx);
    }

    pub fn set_sources(&mut self, sources: Option<SourceManager>, budget: u32, cx: &mut App) {
        self.mount(Kind::Cover, &[], |tile| cx.drop_image(tile, None));
        let retired_loads = self.retired_loads + self.loading.len();
        *self = Self::new(budget, sources);
        self.retired_loads = retired_loads;
    }

    pub fn get(&self, location: &PageLocation) -> Option<&Result<RenderedPage, String>> {
        self.mounted.get(location)?.as_ref()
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
        self.request(
            Kind::Page(context.map(Arc::new)),
            mounted,
            prefetch,
            window,
            cx,
        );
    }

    pub fn thumbnails(
        &mut self,
        locations: &[&PageLocation],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        self.request(Kind::Cover, locations, &[], window, cx);
    }

    fn mount(
        &mut self,
        kind: Kind,
        locations: &[&PageLocation],
        mut release: impl FnMut(Arc<RenderImage>),
    ) {
        let mut wanted: HashSet<_> = locations.iter().copied().collect();
        self.mounted.retain(|location, slot| {
            if self.kind == kind && wanted.remove(location) {
                return true;
            }
            if let Some(Ok(page)) = slot.take() {
                // A page just left the screen. Don't download it again merely
                // because it now falls inside the speculative look-behind.
                if page.source_bytes.is_some() {
                    self.prefetched.insert(location.clone());
                }
                for tile in page.tiles {
                    release(tile);
                }
            }
            false
        });
        if self.kind != kind {
            self.prefetched.clear();
        }
        self.kind = kind;
        for location in wanted {
            self.mounted.insert(location.clone(), None);
        }
    }

    fn complete(
        &mut self,
        kind: Kind,
        location: PageLocation,
        result: Option<Result<RenderedPage, String>>,
    ) {
        let job = (kind, location);
        self.loading.remove(&job);
        if self.stale.remove(&job) {
            if let PageLocation::LocalFile { path } = &job.1 {
                let cache = match job.0 {
                    Kind::Cover => &self.pipeline.covers,
                    Kind::Page(_) => &self.pipeline.pages,
                };
                cache.invalidate_where(|key| key.strip_prefix("local/") == Some(path.as_str()));
            }
            return;
        }
        let (kind, location) = job;
        if self.kind == kind
            && let Some(slot) = self.mounted.get_mut(&location)
            && let Some(result) = result
        {
            if let Err(error) = &result {
                eprintln!("Loading {location:?}: {error}");
            }
            *slot = Some(result);
        }
    }

    fn schedule(
        &mut self,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
    ) -> Vec<(PageLocation, bool)> {
        const VIEW_LIMIT: usize = 4;
        const GLOBAL_LIMIT: usize = 12;
        self.prefetched
            .retain(|location| prefetch.contains(&location));
        let mut active = self
            .loading
            .iter()
            .filter(|(kind, location)| {
                kind == &self.kind
                    && (self.mounted.contains_key(location) || prefetch.contains(&location))
            })
            .count();
        let mut jobs = Vec::new();
        // Reconsider priority at every completion instead of queuing an
        // unbounded backlog when the user scrolls or jumps to the end.
        for &location in mounted.iter().chain(prefetch) {
            if active >= VIEW_LIMIT || self.loading.len() + self.retired_loads >= GLOBAL_LIMIT {
                break;
            }
            let render = self.mounted.contains_key(location);
            if self.get(location).is_some()
                || (!render && self.prefetched.contains(location))
                || !self.loading.insert((self.kind.clone(), location.clone()))
            {
                continue;
            }
            if !render {
                self.prefetched.insert(location.clone());
            }
            jobs.push((location.clone(), render));
            active += 1;
        }
        jobs
    }

    fn request(
        &mut self,
        kind: Kind,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        self.mount(kind, mounted, |tile| {
            cx.drop_image(tile, Some(window));
        });
        for (location, render) in self.schedule(mounted, prefetch) {
            let pipeline = self.pipeline.clone();
            let kind = self.kind.clone();
            let task = cx.background_spawn(async move {
                let result = pipeline.load(&kind, &location, render);
                (pipeline, kind, location, result)
            });
            cx.spawn(async move |shell, cx| {
                let (pipeline, kind, location, result) = task.await;
                if let Err(error) = shell.update(cx, |shell, cx| {
                    let media = &mut shell.media;
                    if Arc::ptr_eq(&pipeline, &media.pipeline) {
                        media.complete(kind, location, result);
                    } else {
                        media.retired_loads -= 1;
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
    fn stale_covers_and_chapters_do_not_occupy_visible_slots() {
        let mut media = MediaWindow::new(16, None);
        let locations = (0..5)
            .map(|i| PageLocation::RemoteUrl {
                source_id: koma_core::SourceId("demo".into()),
                url: format!("https://demo/{i}"),
            })
            .collect::<Vec<_>>();
        let mounted = locations.iter().collect::<Vec<_>>();
        // Reuse identical URLs across cover/image hooks and chapters.
        for kind in [Kind::Cover, remote_kind("one"), remote_kind("two")] {
            media.mount(kind, &mounted, drop);
            let jobs = media.schedule(&mounted, &[]);
            assert_eq!(jobs.len(), 4);
            assert!(jobs.iter().all(|(_, render)| *render));
            assert_eq!(media.schedule(&mounted, &[]), []);
        }
        assert_eq!(media.loading.len(), 12);
        media.mount(remote_kind("three"), &mounted, drop);
        assert_eq!(media.schedule(&mounted, &[]), []);
        media.complete(Kind::Cover, locations[0].clone(), Some(Err("stale".into())));
        assert!(media.get(&locations[0]).is_none());
        assert_eq!(
            media.schedule(&mounted, &[]),
            [(locations[0].clone(), true)]
        );
    }

    #[test]
    fn remote_prefetch_transfers_bytes_and_releases_them_on_unmount() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None);
        let kind = remote_kind("one");
        let location = PageLocation::RemoteUrl {
            source_id: koma_core::SourceId("demo".into()),
            url: "https://demo/page".into(),
        };
        let mut encoded = std::io::Cursor::new(Vec::new());
        RgbaImage::new(2, 2).write_to(&mut encoded, image::ImageFormat::Png)?;
        let bytes: Arc<[u8]> = encoded.get_ref().clone().into();
        let weak = Arc::downgrade(&bytes);
        let key = format!("{kind:?}/{location:?}");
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
        media.mount(kind, &[], drop);
        assert!(weak.upgrade().is_none());
        assert_eq!(media.schedule(&[], &[&location]), []);
        Ok(())
    }

    #[test]
    fn preserves_bgra_bytes_and_rejects_short_buffers() -> Result<(), String> {
        let mut decoded = DecodedImage {
            width: 1,
            height: 1,
            bgra8: vec![10, 20, 30, 255],
        };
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
        let mut media = MediaWindow::new(16, None);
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
        assert_eq!(media.invalidate_local_dir(&dir).len(), 1);
        assert!(media.get(&location).is_none());
        assert!(media.pipeline.covers.get(&key).is_none());
        assert!(media.pipeline.pages.get(&key).is_none());
        media.mount(kind.clone(), &[&location], drop);
        assert_eq!(media.schedule(&[&location], &[]).len(), 1);
        let late = media.pipeline.load(&kind, &location, true);
        let new = media
            .pipeline
            .pages
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("missing updated pixels"))?;
        assert_ne!(old, new);
        assert_eq!(new.bgra8, [255, 0, 0, 255]);
        std::fs::remove_file(path)?;
        assert_eq!(media.invalidate_local_dir(&dir).len(), 0);
        media.mount(kind.clone(), &[&location], drop);
        media.pipeline.pages.insert(key.clone(), new);
        media.complete(kind, location.clone(), late);
        assert!(media.get(&location).is_none());
        assert!(media.pipeline.pages.get(&key).is_none());
        assert_eq!(media.schedule(&[&location], &[]).len(), 1);
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn prefetch_only_warms_cache_and_late_results_cannot_remount_pages() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16, None);
        let path = std::env::temp_dir().join(format!("koma-prefetch-{}.png", std::process::id()));
        RgbaImage::new(4, 4).save(&path)?;
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let result = media.pipeline.load(&Kind::Page(None), &location, false);
        std::fs::remove_file(path)?;
        assert!(result.is_none());
        assert_eq!(media.pipeline.pages.weighted_size(), 64);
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
}
