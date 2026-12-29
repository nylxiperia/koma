use std::sync::Arc;

use moka::sync::Cache;

use crate::DecodedImage;

type ImageWithSourceId = (Arc<DecodedImage>, Arc<[u8]>, Option<Arc<str>>);

#[derive(Clone)]
struct CachedImage {
    pixels: Arc<DecodedImage>,
    source: Option<Arc<[u8]>>,
    content_id: Option<Arc<str>>,
}

/// Clones share one byte budget.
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
        self.insert_with_id(key, image, None);
    }

    /// Store decoded pixels alongside their optional content ID.
    pub fn insert_with_id(
        &self,
        key: String,
        pixels: Arc<DecodedImage>,
        content_id: Option<String>,
    ) {
        self.images.insert(
            key,
            CachedImage {
                pixels,
                source: None,
                content_id: content_id.map(Arc::from),
            },
        );
        self.images.run_pending_tasks();
    }

    /// Share the decoded pixels and their optional content ID.
    pub fn get_with_id(&self, key: &str) -> Option<(Arc<DecodedImage>, Option<String>)> {
        let entry = self.images.get(key)?;
        Some((entry.pixels, entry.content_id.as_deref().map(str::to_owned)))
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

    /// All three values come from the same cache entry.
    pub fn get_with_source_id(&self, key: &str) -> Option<ImageWithSourceId> {
        let entry = self.images.get(key)?;
        Some((entry.pixels, entry.source?, entry.content_id))
    }

    pub fn invalidate(&self, key: &str) {
        self.images.invalidate(key);
    }

    pub fn clear(&self) {
        self.images.invalidate_all();
        self.images.run_pending_tasks();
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
    fn content_ids_are_evicted_with_their_pixels() -> Result<(), &'static str> {
        let cache = ImageCache::with_budget_bytes(64);
        cache.insert_with_id("0".into(), Arc::new(image()), Some("0".into()));
        let (_, first) = cache.get_with_id("0").ok_or("missing initial entry")?;
        assert_eq!(first.as_deref(), Some("0"));
        for index in 1..1000 {
            let id = index.to_string();
            cache.insert_with_id(id.clone(), Arc::new(image()), Some(id.clone()));
            if let Some((_, stored)) = cache.get_with_id(&id) {
                assert_eq!(stored, Some(id));
            }
        }
        assert!(cache.entry_count() <= 1);
        assert!(cache.weighted_size() <= 64);
        cache.clear();
        cache.insert_with_id("999".into(), Arc::new(image()), None);
        let (_, stored) = cache
            .get_with_id("999")
            .ok_or("missing entry after clear")?;
        assert_eq!(stored, None);
        Ok(())
    }

    #[test]
    fn clones_share_inserted_entries_and_content_ids() -> Result<(), &'static str> {
        let cache = ImageCache::with_budget_bytes(256);
        assert!(cache.get_with_id("a").is_none());
        let pixels = Arc::new(image());
        cache.insert_with_id("a".into(), pixels.clone(), Some("cid".into()));
        let (b, id_b) = cache
            .clone()
            .get_with_id("a")
            .ok_or("missing cloned entry")?;
        assert!(Arc::ptr_eq(&pixels, &b));
        assert_eq!(id_b.as_deref(), Some("cid"));
        Ok(())
    }

    #[test]
    fn insert_and_get_with_id_roundtrip_and_clear_releases_weight() -> Result<(), &'static str> {
        let cache = ImageCache::with_budget_bytes(256);
        let pixels = Arc::new(image());
        cache.insert_with_id("a".into(), pixels.clone(), Some("hash-a".into()));
        cache.insert_with_id("b".into(), pixels.clone(), None);

        let (p_a, id_a) = cache.get_with_id("a").ok_or("missing a")?;
        assert!(Arc::ptr_eq(&pixels, &p_a));
        assert_eq!(id_a.as_deref(), Some("hash-a"));

        let (p_b, id_b) = cache.get_with_id("b").ok_or("missing b")?;
        assert!(Arc::ptr_eq(&pixels, &p_b));
        assert_eq!(id_b, None);
        assert!(cache.get_with_id("missing").is_none());
        assert_eq!(cache.entry_count(), 2);
        assert_eq!(cache.weighted_size(), 128);

        // clear() must flush pending evictions immediately so weight and count drop to zero.
        cache.clear();
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(cache.weighted_size(), 0);
        assert!(cache.get_with_id("a").is_none());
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
}
