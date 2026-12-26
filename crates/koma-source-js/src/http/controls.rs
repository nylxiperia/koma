use crate::{SourceJsError, SourceJsResult};
use reqwest::{
    Response, StatusCode,
    header::{HeaderValue, RETRY_AFTER},
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc2822};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

#[derive(Clone, Debug)]
pub struct RequestDiagnostic {
    pub host: String,
    /// Zero if the request ended before receiving response headers.
    pub status: u16,
    pub latency_ms: u128,
    pub is_media: bool,
}

#[derive(Clone, Debug, Default)]
pub struct DiagnosticsSnapshot {
    pub total_requests: u64,
    pub rate_limited_rejections: u64,
    pub recent: VecDeque<RequestDiagnostic>,
}

#[derive(Clone, Copy)]
pub(super) enum RequestLane {
    Api,
    Media,
}

const API_CONCURRENCY: usize = 2;
const MEDIA_CONCURRENCY: usize = 4;
const HOST_PRUNE_THRESHOLD: usize = 64;

struct Host {
    api: Arc<Semaphore>,
    media: Arc<Semaphore>,
    cooldown_until: Option<Instant>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            api: Arc::new(Semaphore::new(API_CONCURRENCY)),
            media: Arc::new(Semaphore::new(MEDIA_CONCURRENCY)),
            cooldown_until: None,
        }
    }
}

impl Host {
    fn cooldown(&mut self, now: Instant) -> Option<Instant> {
        self.cooldown_until = self.cooldown_until.filter(|until| *until > now);
        self.cooldown_until
    }

    fn idle(&mut self, now: Instant) -> bool {
        self.cooldown(now).is_none()
            && self.api.available_permits() == API_CONCURRENCY
            && self.media.available_permits() == MEDIA_CONCURRENCY
            && Arc::strong_count(&self.api) == 1
            && Arc::strong_count(&self.media) == 1
    }
}

#[derive(Default)]
struct State {
    hosts: HashMap<String, Host>,
    diagnostics: DiagnosticsSnapshot,
}

#[derive(Default)]
pub(super) struct HostControls {
    state: Mutex<State>,
    // Monotonic ms since process start; 0 means no active cooldown.
    cooldown_deadline_ms: AtomicU64,
}

fn epoch_ms(at: Instant) -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    let ms = at.saturating_duration_since(start).as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX).max(1)
}

fn retry_after(header: Option<&HeaderValue>) -> Duration {
    let secs = header
        .and_then(|v| v.to_str().ok())
        .and_then(|s| retry_seconds(s.trim(), OffsetDateTime::now_utc()))
        .unwrap_or(15);
    Duration::from_secs(secs.clamp(2, 300))
}

pub(super) fn transient_retry_delay(header: Option<&HeaderValue>) -> Option<Duration> {
    let Some(header) = header else {
        return Some(Duration::from_millis(500));
    };
    let secs = header
        .to_str()
        .ok()
        .and_then(|s| retry_seconds(s.trim(), OffsetDateTime::now_utc()))?;
    (secs <= 3).then(|| Duration::from_secs(secs))
}

fn retry_seconds(value: &str, now: OffsetDateTime) -> Option<u64> {
    if let Ok(seconds) = value.parse() {
        return Some(seconds);
    }
    let date = OffsetDateTime::parse(value, &Rfc2822).ok()?;
    u64::try_from(date.unix_timestamp().saturating_sub(now.unix_timestamp())).ok()
}

impl State {
    fn host(&mut self, name: &str) -> &mut Host {
        if self.hosts.len() >= HOST_PRUNE_THRESHOLD && !self.hosts.contains_key(name) {
            let now = Instant::now();
            self.hosts.retain(|_, entry| !entry.idle(now));
        }
        self.hosts.entry(name.to_owned()).or_default()
    }

    fn check(&mut self, host: &str) -> SourceJsResult<()> {
        let now = Instant::now();
        if let Some(until) = self.hosts.get_mut(host).and_then(|h| h.cooldown(now)) {
            self.diagnostics.rate_limited_rejections += 1;
            let remaining = until - now;
            return Err(SourceJsError::RateLimited {
                host: host.into(),
                retry_after_secs: remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0),
            });
        }
        Ok(())
    }
}

impl HostControls {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_cooldown(&self, host: &str, until: Instant) {
        let mut state = self.state();
        let entry = state.host(host);
        entry.cooldown_until = entry.cooldown_until.max(Some(until));
        let deadline = epoch_ms(until);
        self.cooldown_deadline_ms
            .fetch_max(deadline, Ordering::Relaxed);
    }

    pub(super) fn is_rate_limited(&self) -> bool {
        let deadline = self.cooldown_deadline_ms.load(Ordering::Relaxed);
        if deadline == 0 {
            return false;
        }
        let now = Instant::now();
        if epoch_ms(now) < deadline {
            return true;
        }
        let mut state = self.state();
        let mut max_until: Option<Instant> = None;
        for host in state.hosts.values_mut() {
            if let Some(until) = host.cooldown(now) {
                max_until = max_until.max(Some(until));
            }
        }
        let next = max_until.map_or(0, epoch_ms);
        self.cooldown_deadline_ms.store(next, Ordering::Relaxed);
        next != 0
    }

    pub(super) fn snapshot(&self) -> DiagnosticsSnapshot {
        self.state().diagnostics.clone()
    }

    pub(super) async fn acquire(
        &self,
        host: String,
        lane: RequestLane,
    ) -> SourceJsResult<InFlight<'_>> {
        let semaphore = {
            let mut state = self.state();
            state.check(&host)?;
            let entry = state.host(&host);
            match lane {
                RequestLane::Api => entry.api.clone(),
                RequestLane::Media => entry.media.clone(),
            }
        };
        let permit = semaphore
            .acquire_owned()
            .await
            .map_err(|_| SourceJsError::Stopped)?;
        // A preceding request may have received a 429 while we were queued.
        let mut state = self.state();
        state.check(&host)?;
        state.diagnostics.total_requests += 1;
        Ok(InFlight {
            controls: self,
            _permit: permit,
            started: Instant::now(),
            host,
            status: 0,
            is_media: matches!(lane, RequestLane::Media),
        })
    }
}

pub(super) struct InFlight<'a> {
    controls: &'a HostControls,
    _permit: OwnedSemaphorePermit,
    started: Instant,
    host: String,
    status: u16,
    is_media: bool,
}

impl InFlight<'_> {
    pub(super) fn response(&mut self, response: &Response, effective_host: Option<&str>) {
        if let Some(host) = effective_host {
            self.host = host.to_ascii_lowercase();
        }
        self.status = response.status().as_u16();
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            let until = Instant::now() + retry_after(response.headers().get(RETRY_AFTER));
            self.controls.set_cooldown(&self.host, until);
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut state = self.controls.state();
        let recent = &mut state.diagnostics.recent;
        if recent.len() == 32 {
            recent.pop_front();
        }
        recent.push_back(RequestDiagnostic {
            host: std::mem::take(&mut self.host),
            status: self.status,
            latency_ms: self.started.elapsed().as_millis(),
            is_media: self.is_media,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_http_date() -> SourceJsResult<()> {
        let now = OffsetDateTime::from_unix_timestamp(784_111_757)
            .map_err(|e| SourceJsError::Invalid(e.to_string()))?;
        assert_eq!(
            retry_seconds("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(20)
        );
        assert_eq!(
            retry_seconds("Sun, 06 Nov 1994 08:49:37 +0000", now),
            Some(20)
        );
        assert_eq!(
            retry_after(Some(&HeaderValue::from_static(
                "Sun, 06 Nov 1994 08:49:37 GMT"
            )))
            .as_secs(),
            15
        );
        Ok(())
    }

    #[tokio::test]
    async fn reclaims_only_idle_hosts() -> SourceJsResult<()> {
        let controls = HostControls::default();
        let _flight = controls
            .acquire("active".into(), RequestLane::Media)
            .await?;
        let waiting = controls.state().host("waiting").api.clone();
        controls.set_cooldown("cooling", Instant::now() + Duration::from_secs(60));
        controls.set_cooldown("expired", Instant::now());
        assert!(controls.is_rate_limited());
        let mut state = controls.state();
        assert!(
            state
                .hosts
                .get_mut("expired")
                .is_some_and(|h| h.cooldown(Instant::now()).is_none())
        );
        for i in 0..HOST_PRUNE_THRESHOLD {
            state.host(&i.to_string());
        }
        assert!(!state.hosts.contains_key("expired"));
        assert!(!state.hosts.contains_key("0"));
        assert!(state.hosts.contains_key("active"));
        assert!(state.hosts.contains_key("cooling"));
        assert!(Arc::ptr_eq(&state.hosts["waiting"].api, &waiting));
        Ok(())
    }

    #[test]
    fn cooldown_is_bounded() {
        assert_eq!(retry_after(None).as_secs(), 15);
        for (input, seconds) in [
            ("0", 2),
            ("1", 2),
            ("302", 300),
            ("-1", 15),
            ("invalid", 15),
        ] {
            assert_eq!(
                retry_after(Some(&HeaderValue::from_static(input))).as_secs(),
                seconds
            );
        }
    }

    #[tokio::test]
    async fn queued_request_rechecks_cooldown_and_recovers_after_expiry() -> SourceJsResult<()> {
        let controls = HostControls::default();
        let acquire = || controls.acquire("a".into(), RequestLane::Api);
        let first = acquire().await?;
        let _second = acquire().await?;
        let queued = acquire();
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("third API request was not queued"),
            () = std::future::ready(()) => {}
        }
        controls.set_cooldown("a", Instant::now() + Duration::from_secs(10));
        drop(first);
        assert!(matches!(
            queued.await,
            Err(SourceJsError::RateLimited { .. })
        ));
        drop(controls.acquire("b".into(), RequestLane::Api).await?);
        controls
            .state()
            .hosts
            .entry("a".into())
            .or_default()
            .cooldown_until = Some(Instant::now());
        controls.cooldown_deadline_ms.store(1, Ordering::Relaxed);
        assert!(!controls.is_rate_limited());
        drop(acquire().await?);
        Ok(())
    }

    #[tokio::test]
    async fn independent_host_lanes_and_bounded_history() -> SourceJsResult<()> {
        let controls = HostControls::default();
        let mut permits = Vec::new();
        for (lane, count) in [(RequestLane::Api, 2), (RequestLane::Media, 4)] {
            for _ in 0..count {
                permits.push(controls.acquire("a".into(), lane).await?);
            }
            assert!(
                tokio::time::timeout(Duration::ZERO, controls.acquire("a".into(), lane))
                    .await
                    .is_err()
            );
            drop(controls.acquire("b".into(), lane).await?);
        }
        drop(permits);
        for _ in 0..32 {
            drop(controls.acquire("c".into(), RequestLane::Media).await?);
        }
        let stats = controls.snapshot();
        assert_eq!(stats.total_requests, 40);
        assert_eq!(stats.recent.len(), 32);
        assert!(stats.recent.iter().all(|r| r.is_media && r.host == "c"));
        Ok(())
    }
}
