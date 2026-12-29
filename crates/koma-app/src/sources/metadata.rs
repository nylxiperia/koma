use anyhow::Result;
use koma_core::{ChapterId, ComicDetail, ComicId, PageLocation, PageRef};
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;

const TTL: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(super) struct MetadataCache {
    pub details: Cache<(ComicId, i64), ComicDetail, 128>,
    pub pages: Cache<(ComicId, ChapterId, i64), Vec<PageRef>, 256>,
}

const TICKET_PREFIX: &[u8] = b"komiic-ticket:";
const EXPIRY_PARAMS: &[&str] = &[
    "expires",
    "exp",
    "expiresat",
    "x-amz-signature",
    "q-sign-time",
    "q-key-time",
    "auth_key",
];

fn has_expiry_query_param(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some((_, query_and_frag)) = lower.split_once('?') else {
        return false;
    };
    let query = query_and_frag.split('#').next().unwrap_or(query_and_frag);
    let normalized = query
        .replace("%3f", "&")
        .replace("%26", "&")
        .replace("%3d", "=");
    normalized.split('&').any(|pair| {
        let segments: Vec<_> = pair.split('=').collect();
        segments.len() >= 2
            && segments[..segments.len() - 1].iter().any(|segment| {
                let key = segment.rsplit(['/', '?', '&']).next().unwrap_or(segment);
                EXPIRY_PARAMS.contains(&key)
            })
    })
}

pub(crate) fn reusable_location(location: &PageLocation) -> bool {
    let PageLocation::RemoteUrl { url, .. } = location else {
        return false;
    };
    let trimmed = url.trim();
    !trimmed
        .as_bytes()
        .get(..TICKET_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(TICKET_PREFIX))
        && !has_expiry_query_param(trimmed)
}

pub(super) fn reusable_detail(detail: &ComicDetail) -> bool {
    detail.summary.cover.as_ref().is_none_or(reusable_location)
}

pub(super) fn reusable(pages: &[PageRef]) -> bool {
    !pages.is_empty() && pages.iter().all(|page| reusable_location(&page.location))
}

type Flight<V> = OnceCell<Result<Arc<V>, String>>;

struct Entries<K, V> {
    ready: HashMap<K, (Instant, Arc<V>)>,
    pending: HashMap<K, std::sync::Weak<Flight<V>>>,
}

pub(super) struct Cache<K, V, const CAP: usize>(Mutex<Entries<K, V>>);

impl<K, V, const CAP: usize> Default for Cache<K, V, CAP> {
    fn default() -> Self {
        Self(Mutex::new(Entries {
            ready: HashMap::new(),
            pending: HashMap::new(),
        }))
    }
}

impl<K: Eq + Hash + Clone, V: Clone, const CAP: usize> Cache<K, V, CAP> {
    fn entries(&self) -> MutexGuard<'_, Entries<K, V>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(super) fn contains(&self, key: &K) -> bool {
        self.entries().ready.contains_key(key)
    }

    pub fn invalidate(&self, matches: impl Fn(&K) -> bool) {
        let mut entries = self.entries();
        entries.ready.retain(|key, _| !matches(key));
        entries.pending.retain(|key, _| !matches(key));
    }

    pub async fn load(
        &self,
        key: K,
        refresh: bool,
        fetch: impl Future<Output = Result<V>>,
        reusable: impl Fn(&V) -> bool,
    ) -> Result<V> {
        let flight = {
            let mut entries = self.entries();
            let now = Instant::now();
            if refresh {
                entries.ready.remove(&key);
                entries.pending.remove(&key);
            } else if let Some((expires, value)) = entries.ready.get(&key) {
                if *expires > now {
                    return Ok((**value).clone());
                }
                entries.ready.remove(&key);
            }
            // Only callers own a flight. Cancellation releases the cell, or
            // lets another waiter initialize it if one is still interested.
            entries.pending.retain(|_, f| f.strong_count() > 0);
            let slot = entries.pending.entry(key.clone()).or_default();
            slot.upgrade().unwrap_or_else(|| {
                let flight = Arc::new(OnceCell::new());
                *slot = Arc::downgrade(&flight);
                flight
            })
        };
        let result = flight
            .get_or_init(|| async {
                let result = fetch.await;
                let cacheable = result.as_ref().is_ok_and(reusable);
                let result = result.map(Arc::new).map_err(|error| error.to_string());
                let mut entries = self.entries();
                // Invalidation detaches the old flight even if it finishes last.
                if entries
                    .pending
                    .get(&key)
                    .is_some_and(|f| f.ptr_eq(&Arc::downgrade(&flight)))
                {
                    entries.pending.remove(&key);
                    if let Ok(value) = &result
                        && cacheable
                    {
                        let now = Instant::now();
                        if entries.ready.len() >= CAP {
                            entries.ready.retain(|_, (expires, _)| *expires > now);
                        }
                        if entries.ready.len() >= CAP
                            && let Some(oldest) = entries
                                .ready
                                .iter()
                                .min_by_key(|(_, (time, _))| *time)
                                .map(|(k, _)| k.clone())
                        {
                            entries.ready.remove(&oldest);
                        }
                        entries.ready.insert(key, (now + TTL, Arc::clone(value)));
                    }
                }
                result
            })
            .await;
        match result {
            Ok(value) => Ok((**value).clone()),
            Err(error) => Err(anyhow::Error::msg(error.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn empty_chapter_pages_are_transient() {
        assert!(!reusable(&[]));
    }

    #[tokio::test]
    async fn forced_refresh_detaches_an_older_fetch() -> Result<()> {
        let cache = Cache::<u8, u8, 2>::default();
        let (release, wait) = tokio::sync::oneshot::channel();
        let old = cache.load(
            1,
            false,
            async {
                wait.await?;
                Ok(1)
            },
            |_| true,
        );
        tokio::pin!(old);
        tokio::select! {
            biased;
            _ = &mut old => panic!("old request finished before release"),
            () = std::future::ready(()) => {}
        }
        tokio::select! {
            biased;
            fresh = cache.load(1, true, async { Ok(2) }, |_| true) => assert_eq!(fresh?, 2),
            () = std::future::ready(()) => panic!("refresh joined old request"),
        }
        assert!(release.send(()).is_ok());
        assert_eq!(old.await?, 1);
        assert_eq!(cache.load(1, false, async { Ok(3) }, |_| true).await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn coalesces_misses_retries_errors_and_expires_oldest() -> Result<()> {
        let cache = Cache::<u8, u8, 2>::default();
        let calls = Cell::new(0);
        let load = |key, refresh| {
            cache.load(
                key,
                refresh,
                async {
                    calls.set(calls.get() + 1);
                    tokio::task::yield_now().await;
                    Ok(calls.get())
                },
                |_| true,
            )
        };
        let (a, b) = tokio::try_join!(load(1, false), load(1, false))?;
        assert_eq!((a, b), (1, 1));
        assert_eq!(load(1, false).await?, 1);
        assert_eq!(load(1, true).await?, 2);
        cache
            .entries()
            .ready
            .insert(1, (Instant::now(), Arc::new(2)));
        assert_eq!(load(1, false).await?, 3);
        cache
            .entries()
            .ready
            .insert(1, (Instant::now() + Duration::from_secs(1), Arc::new(3)));
        load(2, false).await?;
        load(3, false).await?;
        assert_eq!(cache.entries().ready.len(), 2);
        assert!(!cache.entries().ready.contains_key(&1));
        assert!(
            cache
                .load(1, false, async { anyhow::bail!("offline") }, |_| true)
                .await
                .is_err()
        );
        assert_eq!(load(1, false).await?, 6);
        Ok(())
    }

    #[tokio::test]
    async fn invalidation_detaches_in_flight_stale_result() -> Result<()> {
        let cache = Cache::<u8, u8, 2>::default();
        let slow = cache.load(
            1,
            false,
            async {
                cache.invalidate(|_| true);
                cache.load(1, false, async { Ok(2) }, |_| true).await?;
                Ok(1)
            },
            |_| true,
        );
        assert_eq!(slow.await?, 1);
        assert_eq!(cache.load(1, false, async { Ok(3) }, |_| true).await?, 2);
        Ok(())
    }
}
