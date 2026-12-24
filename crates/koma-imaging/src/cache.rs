use std::sync::Arc;

use moka::sync::Cache;

use crate::{DecodedImage, ImagingResult};

/// Clones share one byte budget and coalesce concurrent loads of the same key.
#[derive(Clone)]
pub struct ImageCache {
    images: Cache<String, Arc<DecodedImage>>,
    budget: u64,
}

impl ImageCache {
    pub fn with_budget_mib(mib: u32) -> Self {
        Self::with_budget_bytes(u64::from(mib.max(16)) * 1024 * 1024)
    }

    pub fn with_budget_bytes(budget: u64) -> Self {
        let images = Cache::builder()
            .max_capacity(budget)
            .weigher(|_: &String, img: &Arc<DecodedImage>| {
                img.byte_len().min(u32::MAX as usize) as u32
            })
            .build();
        Self { images, budget }
    }

    pub fn get(&self, key: &str) -> Option<Arc<DecodedImage>> {
        self.images.get(key)
    }

    pub fn insert(&self, key: String, image: Arc<DecodedImage>) {
        self.images.insert(key, image);
        self.images.run_pending_tasks();
    }

    pub fn get_or_try_insert_with(
        &self,
        key: String,
        load: impl FnOnce() -> ImagingResult<DecodedImage>,
    ) -> ImagingResult<Arc<DecodedImage>> {
        let result = self
            .images
            .try_get_with(key, || load().map(Arc::new))
            .map_err(Arc::unwrap_or_clone);
        if result.is_ok() {
            self.images.run_pending_tasks();
        }
        result
    }

    pub fn clear(&self) {
        self.images.invalidate_all();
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
}
