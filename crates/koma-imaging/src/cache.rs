use std::sync::Arc;

use moka::sync::Cache;

use crate::{DecodedImage, ImagingResult};

type ImageWithSourceId = (Arc<DecodedImage>, Arc<[u8]>, Option<Arc<str>>);

#[derive(Clone)]
struct CachedImage {
    pixels: Arc<DecodedImage>,
    source: Option<Arc<[u8]>>,
    content_id: Option<Arc<str>>,
}

/// Clones share one byte budget and coalesce concurrent loads of the same key.
#[derive(Clone)]
pub struct ImageCache {
    images: Cache<String, CachedImage>,
    budget: u64,
}

impl ImageCache {
    pub fn with_budget_mib(mib: u32) -> Self {
        Self::with_budget_bytes(u64::from(mib.max(16)) * 1024 * 1024)
    }

    pub fn with_budget_bytes(budget: u64) -> Self {
        let images = Cache::builder()
            .max_capacity(budget)
            .weigher(|_: &String, img: &CachedImage| {
                let encoded = img.source.as_ref().map_or(0, |bytes| bytes.len());
                img.pixels
                    .byte_len()
                    .saturating_add(encoded)
                    .min(u32::MAX as usize) as u32
            })
            .build();
        Self { images, budget }
    }

    pub fn get(&self, key: &str) -> Option<Arc<DecodedImage>> {
        self.images.get(key).map(|entry| entry.pixels)
    }

    pub fn insert(&self, key: String, image: Arc<DecodedImage>) {
        self.images.insert(
            key,
            CachedImage {
                pixels: image,
                source: None,
                content_id: None,
            },
        );
        self.images.run_pending_tasks();
    }

    /// Keep speculative pixels and their exact input together under one eviction budget.
    pub fn insert_with_source(&self, key: String, pixels: Arc<DecodedImage>, source: Arc<[u8]>) {
        self.insert_with_source_id(key, pixels, source, None);
    }

    /// Store the original bytes and their optional content ID alongside the pixels.
    pub fn insert_with_source_id(
        &self,
        key: String,
        pixels: Arc<DecodedImage>,
        source: Arc<[u8]>,
        content_id: Option<Arc<str>>,
    ) {
        self.images.insert(
            key,
            CachedImage {
                pixels,
                source: Some(source),
                content_id,
            },
        );
        self.images.run_pending_tasks();
    }

    /// Share the decoded pixels and their original bytes without evicting either.
    pub fn get_with_source(&self, key: &str) -> Option<(Arc<DecodedImage>, Arc<[u8]>)> {
        let entry = self.images.get(key)?;
        Some((entry.pixels, entry.source?))
    }

    /// All three values come from the same cache entry.
    pub fn get_with_source_id(&self, key: &str) -> Option<ImageWithSourceId> {
        let entry = self.images.get(key)?;
        Some((entry.pixels, entry.source?, entry.content_id))
    }

    /// Remove a pair and transfer ownership to the caller.
    pub fn take_with_source(&self, key: &str) -> Option<(Arc<DecodedImage>, Arc<[u8]>)> {
        let entry = self.images.remove(key)?;
        self.images.run_pending_tasks();
        Some((entry.pixels, entry.source?))
    }

    pub fn get_or_try_insert_with(
        &self,
        key: String,
        load: impl FnOnce() -> ImagingResult<DecodedImage>,
    ) -> ImagingResult<Arc<DecodedImage>> {
        self.get_or_load(key, || load().map(|image| (image, None)))
            .map(|entry| entry.pixels)
    }

    /// The content ID shares the pixels' lifetime, including coalesced prefetches.
    pub fn get_or_try_insert_with_id(
        &self,
        key: String,
        load: impl FnOnce() -> ImagingResult<(DecodedImage, Option<String>)>,
    ) -> ImagingResult<(Arc<DecodedImage>, Option<String>)> {
        let entry = self.get_or_load(key, load)?;
        Ok((entry.pixels, entry.content_id.as_deref().map(str::to_owned)))
    }

    fn get_or_load(
        &self,
        key: String,
        load: impl FnOnce() -> ImagingResult<(DecodedImage, Option<String>)>,
    ) -> ImagingResult<CachedImage> {
        let mut inserted = false;
        let entry = self
            .images
            .try_get_with(key, || {
                let (image, content_id) = load()?;
                inserted = true;
                Ok::<_, crate::ImagingError>(CachedImage {
                    pixels: Arc::new(image),
                    source: None,
                    content_id: content_id.map(Arc::from),
                })
            })
            .map_err(Arc::unwrap_or_clone)?;
        if inserted {
            self.images.run_pending_tasks();
        }
        Ok(entry)
    }

    pub fn invalidate(&self, key: &str) {
        self.images.invalidate(key);
    }

    pub fn clear(&self) {
        self.images.invalidate_all();
    }

    pub fn invalidate_where(&self, matches: impl Fn(&str) -> bool) {
        for (key, _) in &self.images {
            if matches(&key) {
                self.images.invalidate(key.as_str());
            }
        }
        self.images.run_pending_tasks();
    }

    /// Flush deferred evictions before sampling the cache statistics.
    pub fn run_pending_tasks(&self) {
        self.images.run_pending_tasks();
    }

    pub fn weighted_size(&self) -> u64 {
        self.images.weighted_size()
    }

    pub fn entry_count(&self) -> u64 {
        self.images.entry_count()
    }

    pub const fn budget_bytes(&self) -> u64 {
        self.budget
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImagingError;

    fn image() -> DecodedImage {
        DecodedImage {
            width: 4,
            height: 4,
            bgra8: vec![0; 64],
        }
    }

    #[test]
    fn evicts_by_pixel_bytes() {
        assert_eq!(
            ImageCache::with_budget_mib(1).budget_bytes(),
            16 * 1024 * 1024
        );
        let cache = ImageCache::with_budget_bytes(128);
        for i in 0..10 {
            cache.insert(i.to_string(), Arc::new(image()));
        }
        cache.run_pending_tasks();
        assert!(cache.weighted_size() <= cache.budget_bytes());
        assert_eq!(cache.weighted_size(), 64 * cache.entry_count());
        assert!(cache.entry_count() > 0);
        cache.clear();
        cache.run_pending_tasks();
        assert_eq!(cache.entry_count(), 0);
    }

    #[test]
    fn content_ids_are_evicted_with_their_pixels() -> ImagingResult<()> {
        let cache = ImageCache::with_budget_bytes(64);
        for index in 0..1000 {
            let id = index.to_string();
            let (_, stored) =
                cache.get_or_try_insert_with_id(id.clone(), || Ok((image(), Some(id.clone()))))?;
            assert_eq!(stored, Some(id));
        }
        assert!(cache.entry_count() <= 1);
        cache.clear();
        let (_, stored) = cache.get_or_try_insert_with_id("999".into(), || Ok((image(), None)))?;
        assert_eq!(stored, None);
        Ok(())
    }

    #[test]
    fn clones_share_successful_loads_only() -> ImagingResult<()> {
        let cache = ImageCache::with_budget_bytes(256);
        let fail = || Err(ImagingError::DecodeFailed("corrupt".into()));
        assert!(cache.get_or_try_insert_with("a".into(), fail).is_err());
        assert!(cache.get("a").is_none());
        let a = cache.get_or_try_insert_with("a".into(), || Ok(image()))?;
        let b = cache.clone().get_or_try_insert_with("a".into(), fail)?;
        assert!(Arc::ptr_eq(&a, &b));
        Ok(())
    }

    #[test]
    fn source_ids_are_shared_and_invalidation_is_targeted() -> Result<(), &'static str> {
        let cache = ImageCache::with_budget_bytes(256);
        let pixels = Arc::new(image());
        let source: Arc<[u8]> = Arc::from([1, 2, 3]);
        let id: Arc<str> = Arc::from("hash");
        cache.insert_with_source_id("a".into(), pixels.clone(), source.clone(), Some(id.clone()));
        cache.insert_with_source("b".into(), pixels.clone(), source.clone());
        let (p, s, stored) = cache.get_with_source_id("a").ok_or("missing entry")?;
        assert!(Arc::ptr_eq(&pixels, &p) && Arc::ptr_eq(&source, &s));
        assert!(Arc::ptr_eq(&id, &stored.ok_or("missing id")?));
        cache.invalidate("a");
        assert!(cache.get_with_source_id("a").is_none());
        assert_eq!(cache.get_with_source_id("b"), Some((pixels, source, None)));
        Ok(())
    }

    #[test]
    fn concurrent_loads_are_coalesced() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let cache = ImageCache::with_budget_bytes(256);
        let calls = AtomicUsize::new(0);
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    let result = cache.get_or_try_insert_with_id("same".into(), || {
                        calls.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        Ok((image(), Some("shared".into())))
                    });
                    assert!(matches!(result, Ok((_, Some(id))) if id == "shared"));
                });
            }
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
