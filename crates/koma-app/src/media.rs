//! Background I/O and decoding, plus a UI-owned window of GPUI textures.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui::{App, Div, ImageSource, ObjectFit, Pixels, RenderImage, Window, img, prelude::*};
use image::{Frame, RgbaImage};
use koma_core::PageLocation;
use koma_imaging::{
    DecodedImage, ImageCache, ImagingError, ThumbnailSpec, decode_bgra8, decode_thumbnail_bgra8,
    resize_bgra8,
};
use koma_storage::{LocalPageReader, read_page_bytes};
use smallvec::smallvec;

use crate::views::AppShell;

struct Pipeline {
    reader: LocalPageReader,
    pages: ImageCache,
    covers: ImageCache,
}

const TEXTURE_LIMIT: u32 = 16_384;

pub struct RenderedPage {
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
        kind: Kind,
        location: &PageLocation,
        render: bool,
    ) -> Option<Result<RenderedPage, String>> {
        let key = format!("{location:?}");
        let decoded = match kind {
            Kind::Cover => self.covers.get_or_try_insert_with(key, || {
                let bytes = read_page_bytes(location)
                    .map_err(|e| ImagingError::DecodeFailed(e.to_string()))?;
                decode_thumbnail_bgra8(&bytes, ThumbnailSpec::COVER_GRID)
            }),
            Kind::Page => self.pages.get_or_try_insert_with(key, || {
                let bytes = self
                    .reader
                    .read_page_bytes(location)
                    .map_err(|e| ImagingError::DecodeFailed(e.to_string()))?;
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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Cover,
    Page,
}

/// Only the UI thread owns this map. Keep IDs stable across frames, and
/// explicitly release atlas entries when they leave the working set.
pub struct MediaWindow {
    pipeline: Arc<Pipeline>,
    kind: Kind,
    mounted: HashMap<PageLocation, Option<Result<RenderedPage, String>>>,
    loading: HashSet<(Kind, PageLocation)>,
    // Attempt each speculative load once per window, even on failure or eviction.
    prefetched: HashSet<PageLocation>,
}

impl MediaWindow {
    pub fn new(budget: u32) -> Self {
        Self {
            pipeline: Arc::new(Pipeline {
                reader: LocalPageReader::new(),
                pages: ImageCache::with_budget_mib(budget),
                covers: ImageCache::with_budget_mib(64),
            }),
            kind: Kind::Cover,
            mounted: HashMap::new(),
            loading: HashSet::new(),
            prefetched: HashSet::new(),
        }
    }

    pub fn page_reader(&self) -> LocalPageReader {
        self.pipeline.reader.clone()
    }

    pub fn reset(&mut self, budget: u32, cx: &mut App) {
        self.mount(self.kind, &[], |tile| cx.drop_image(tile, None));
        *self = Self::new(budget);
    }

    pub fn get(&self, location: &PageLocation) -> Option<&Result<RenderedPage, String>> {
        self.mounted.get(location)?.as_ref()
    }

    pub fn pages(
        &mut self,
        mounted: &[&PageLocation],
        prefetch: &[&PageLocation],
        window: &mut Window,
        cx: &mut Context<AppShell>,
    ) {
        self.request(Kind::Page, mounted, prefetch, window, cx);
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
                for tile in page.tiles {
                    release(tile);
                }
            }
            false
        });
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
        if self.kind == kind
            && let Some(slot) = self.mounted.get_mut(&location)
            && let Some(result) = result
        {
            if let Err(error) = &result {
                eprintln!("Loading {location:?}: {error}");
            }
            *slot = Some(result);
        }
        self.loading.remove(&(kind, location));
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
        self.prefetched
            .retain(|location| prefetch.contains(&location));
        // Reconsider priority at every completion instead of queuing an
        // unbounded backlog when the user scrolls or jumps to the end.
        for &location in mounted.iter().chain(prefetch) {
            if self.loading.len() >= 3 {
                break;
            }
            let render = self.mounted.contains_key(location);
            if self.get(location).is_some()
                || (!render && self.prefetched.contains(location))
                || !self.loading.insert((kind, location.clone()))
            {
                continue;
            }
            if !render {
                self.prefetched.insert(location.clone());
            }
            let pipeline = self.pipeline.clone();
            let location = location.clone();
            let task = cx.background_spawn(async move {
                let result = pipeline.load(kind, &location, render);
                (pipeline, location, result)
            });
            cx.spawn(async move |shell, cx| {
                let (pipeline, location, result) = task.await;
                if let Err(error) = shell.update(cx, |shell, cx| {
                    let media = &mut shell.media;
                    if Arc::ptr_eq(&pipeline, &media.pipeline) {
                        media.complete(kind, location, result);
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn prefetch_only_warms_cache_and_late_results_cannot_remount_pages() -> anyhow::Result<()> {
        let mut media = MediaWindow::new(16);
        let path = std::env::temp_dir().join(format!("koma-prefetch-{}.png", std::process::id()));
        RgbaImage::new(4, 4).save(&path)?;
        let location = PageLocation::LocalFile {
            path: path.to_string_lossy().into_owned(),
        };
        let result = media.pipeline.load(Kind::Page, &location, false);
        std::fs::remove_file(path)?;
        assert!(result.is_none());
        assert_eq!(media.pipeline.pages.weighted_size(), 64);
        media.complete(Kind::Page, location.clone(), result);
        assert!(media.mounted.is_empty());

        media.mount(Kind::Page, &[&location], drop);
        let result = media.pipeline.load(Kind::Page, &location, true);
        media.complete(Kind::Page, location.clone(), result);
        assert!(matches!(media.get(&location), Some(Ok(_))));
        let mut released = 0;
        media.mount(Kind::Page, &[], |_| released += 1);
        assert_eq!(released, 1);
        assert!(media.mounted.is_empty());

        media.mount(Kind::Page, &[&location], drop);
        let result = media.pipeline.load(Kind::Page, &location, true);
        assert!(matches!(result, Some(Ok(_))));
        media.mount(Kind::Page, &[], drop);
        media.complete(Kind::Page, location, result);
        assert!(media.mounted.is_empty());
        Ok(())
    }
}
