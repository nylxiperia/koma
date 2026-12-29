mod controls;
mod cookies;

use crate::{SourceJsError, SourceJsResult};
pub use controls::{DiagnosticsSnapshot, RequestDiagnostic};
use controls::{HostControls, RequestLane};
pub use cookies::Cookie;
use cookies::Cookies;
use encoding_rs::{Encoding, UTF_8};
pub use koma_core::COOKIE_STORE_KEY;
use reqwest::{
    Client, Method, Response, StatusCode,
    header::{CONTENT_TYPE, RETRY_AFTER, USER_AGENT},
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, OnceLock, RwLock, RwLockReadGuard},
    time::Duration,
};
use url::Url;

const DEFAULT_AGENT: &str = concat!("Koma/", env!("CARGO_PKG_VERSION"));

#[derive(Clone)]
pub struct HttpClient {
    active: Arc<RwLock<ActiveClient>>,
    controls: Arc<HostControls>,
    loopback: Option<SocketAddr>,
}

#[derive(Default)]
struct ActiveClient {
    client: OnceLock<Client>,
    cookies: Arc<Cookies>,
}

pub enum HttpBody {
    Text(String),
    Bytes(Vec<u8>),
}
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: HttpBody,
}

const MAX_TEXT_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_BINARY_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

async fn read_limited(mut response: Response, limit: usize) -> SourceJsResult<Vec<u8>> {
    let oversized =
        || SourceJsError::Invalid(format!("HTTP response exceeds size limit of {limit} bytes"));
    let length = response.content_length().unwrap_or_default();
    if length > limit as u64 {
        return Err(oversized());
    }
    // Also enforce the limit on decoded chunks for compressed or unannounced bodies.
    let mut bytes = Vec::with_capacity(length.min(limit as u64).min(8 * 1024 * 1024) as usize);
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - bytes.len() {
            return Err(oversized());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_text(response: Response) -> SourceJsResult<String> {
    let encoding = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|content_type| {
            content_type.split(';').skip(1).find_map(|part| {
                let (key, value) = part.split_once('=')?;
                if key.trim().eq_ignore_ascii_case("charset") {
                    Encoding::for_label(value.trim().trim_matches('"').as_bytes())
                } else {
                    None
                }
            })
        })
        .unwrap_or(UTF_8);
    let bytes = read_limited(response, MAX_TEXT_RESPONSE_BYTES).await?;
    Ok(encoding.decode(&bytes).0.into_owned())
}

impl HttpClient {
    pub fn new() -> SourceJsResult<Self> {
        Self::build(None)
    }

    /// Redirect all requests, including bootstrap traffic, to an offline fixture.
    pub fn for_loopback(address: SocketAddr) -> SourceJsResult<Self> {
        if !address.ip().is_loopback() {
            return Err(SourceJsError::Invalid("expected loopback address".into()));
        }
        Self::build(Some(address))
    }

    pub(crate) fn with_isolated_cookies(&self) -> SourceJsResult<Self> {
        Self::build(self.loopback)
    }

    fn build(loopback: Option<SocketAddr>) -> SourceJsResult<Self> {
        let http = Self {
            active: Arc::default(),
            controls: Arc::default(),
            loopback,
        };
        http.client()?;
        Ok(http)
    }

    fn active(&self) -> RwLockReadGuard<'_, ActiveClient> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // Build lazily after a clear so even a TLS setup failure cannot keep the
    // previous session alive. Requests only hold a client clone across awaits.
    fn client(&self) -> SourceJsResult<Client> {
        let active = self.active();
        if let Some(client) = active.client.get() {
            return Ok(client.clone());
        }
        let mut builder = Client::builder()
            .tls_backend_native()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(6)
            .tcp_keepalive(Duration::from_secs(30))
            .http2_keep_alive_interval(Duration::from_secs(15))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .cookie_provider(active.cookies.clone())
            .gzip(true)
            .brotli(true)
            .deflate(true);
        if self.loopback.is_some() {
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
        }
        let client = builder.build()?;
        Ok(active.client.get_or_init(|| client).clone())
    }

    fn target(&self, mut url: Url) -> SourceJsResult<Url> {
        if let Some(addr) = self.loopback {
            let mut local = Url::parse(&format!("http://{addr}"))?;
            local.set_path(url.path());
            local.set_query(url.query());
            url = local;
        }
        Ok(url)
    }

    pub fn is_rate_limited(&self) -> bool {
        self.controls.is_rate_limited()
    }

    pub fn diagnostics_snapshot(&self) -> DiagnosticsSnapshot {
        self.controls.snapshot()
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &HashMap<String, String>,
        body: Option<Vec<u8>>,
        lane: RequestLane,
    ) -> SourceJsResult<(Response, controls::InFlight<'_>)> {
        // Loopback fixtures share a socket, but still model independent hosts.
        let origin = Url::parse(url)?;
        let host = origin
            .host_str()
            .ok_or_else(|| SourceJsError::Invalid("缺少 HTTP 主机名。".into()))?
            .to_ascii_lowercase();
        let target = self.target(origin)?;
        let can_retry = matches!(method, Method::GET | Method::HEAD) && body.is_none();
        let max_attempts = if can_retry { 3 } else { 1 };
        let mut body = body;
        let client = self.client()?;
        let mut succeeded = None;
        for attempt in 0..max_attempts {
            // Re-acquire per attempt so newly triggered host cooldowns are respected
            // and the lane slot is released during retry backoff.
            let mut flight = self.controls.acquire(host.clone(), lane).await?;
            let mut request = client.request(method.clone(), target.clone());
            let mut user_agent = DEFAULT_AGENT;
            for (name, value) in headers {
                if name.eq_ignore_ascii_case(USER_AGENT.as_str()) {
                    user_agent = value;
                } else {
                    request = request.header(name, value);
                }
            }
            request = request.header(USER_AGENT, user_agent);
            if let Some(bytes) = body.take() {
                request = request.body(bytes);
            }
            match request.send().await {
                Ok(resp) => {
                    let effective_host = if self.loopback.is_none() {
                        resp.url().host_str()
                    } else {
                        None
                    };
                    flight.response(&resp, effective_host);
                    succeeded = Some((resp, flight));
                    break;
                }
                Err(err) if attempt + 1 < max_attempts && is_retryable_send_error(&err) => {
                    drop(flight);
                    // Pooled keep-alive / HTTP2 sockets closed by proxies or CDNs fail
                    // before headers arrive and are evicted from the pool; retry cleanly.
                    if attempt > 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        succeeded.ok_or_else(|| SourceJsError::Invalid("unexpected empty send retry loop".into()))
    }

    pub async fn send_request(
        &self,
        method: &str,
        url: &str,
        headers: &HashMap<String, String>,
        body: Option<Vec<u8>>,
        as_bytes: bool,
    ) -> SourceJsResult<HttpResponse> {
        let method = if let Some(common) = [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::PATCH,
            Method::HEAD,
        ]
        .into_iter()
        .find(|m| method.eq_ignore_ascii_case(m.as_str()))
        {
            common
        } else {
            Method::from_bytes(method.to_ascii_uppercase().as_bytes())
                .map_err(|err| SourceJsError::Invalid(err.to_string()))?
        };
        let lane = if as_bytes {
            RequestLane::Media
        } else {
            RequestLane::Api
        };
        let (response, _flight) = self.send(method, url, headers, body, lane).await?;
        let status = response.status().as_u16();
        let mut headers = HashMap::<String, String>::new();
        for (name, value) in response.headers() {
            let entry = headers.entry(name.to_string());
            // Set-Cookie may contain commas in Expires. Preserve line boundaries.
            let combined = entry
                .and_modify(|text| {
                    text.push_str(if name == reqwest::header::SET_COOKIE {
                        "\n"
                    } else {
                        ", "
                    });
                })
                .or_default();
            combined.push_str(&String::from_utf8_lossy(value.as_bytes()));
        }
        let body = if as_bytes {
            HttpBody::Bytes(read_limited(response, MAX_BINARY_RESPONSE_BYTES).await?)
        } else {
            HttpBody::Text(read_text(response).await?)
        };
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    pub(crate) async fn fetch_text_with_origin(
        &self,
        url: &str,
    ) -> SourceJsResult<(String, String)> {
        for attempt in 0..2 {
            let (response, flight) = self
                .send(Method::GET, url, &HashMap::new(), None, RequestLane::Api)
                .await?;
            if attempt == 0 && response.status() == StatusCode::SERVICE_UNAVAILABLE {
                let delay = controls::transient_retry_delay(response.headers().get(RETRY_AFTER));
                drop(flight);
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            // The offline transport substitutes a socket and disables redirects.
            // Its loopback address is never the catalog's logical origin.
            let final_url = if self.loopback.is_some() {
                Url::parse(url)?.to_string()
            } else {
                response.url().to_string()
            };
            return Ok((read_text(response.error_for_status()?).await?, final_url));
        }
        Err(SourceJsError::Invalid("unexpected empty retry loop".into()))
    }
}

fn is_retryable_send_error(err: &reqwest::Error) -> bool {
    !err.is_timeout()
        && !err.is_builder()
        && !err.is_redirect()
        && !err.is_status()
        && (err.is_request() || err.is_connect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redirect_client(address: SocketAddr) -> SourceJsResult<HttpClient> {
        let client = HttpClient {
            active: Arc::default(),
            controls: Arc::default(),
            loopback: None,
        };
        let transport = Client::builder()
            .no_proxy()
            .resolve("api.example.org", address)
            .resolve("cdn.example.org", address)
            .build()?;
        assert!(client.active().client.set(transport).is_ok());
        Ok(client)
    }

    #[tokio::test]
    async fn scripts_and_catalog_use_effective_cross_origin_url() -> SourceJsResult<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = redirect_client(listener.local_addr()?)?;
        let script = "http://cdn.example.org/src/demo.js";
        let index = "http://cdn.example.org/src/index.json?rev=2";
        let json = r#"[{"name":"Demo","fileName":"demo.js","key":"d","version":"1"}]"#;
        let server = async {
            for (target, body) in [(script, "source"), (index, json)] {
                for (status, text) in [
                    (format!("302 Found\r\nLocation: {target}"), ""),
                    ("200 OK".into(), body),
                ] {
                    let (socket, _) = listener.accept().await?;
                    let mut reader = BufReader::new(socket);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                        line.clear();
                    }
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    reader.get_mut().write_all(reply.as_bytes()).await?;
                }
            }
            SourceJsResult::Ok(())
        };
        let fetch = async {
            let result = client
                .fetch_script_with_origin("http://api.example.org/script")
                .await?;
            assert_eq!(result, ("source".into(), script.into()));
            let entries = client.fetch_catalog("http://api.example.org/index").await?;
            assert_eq!(entries[0].catalog_url, index);
            assert_eq!(entries[0].download_url, script);
            SourceJsResult::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(fetch, server)
        })
        .await
        .map_err(|_| SourceJsError::Timeout("redirect"))??;
        Ok(())
    }

    #[tokio::test]
    async fn redirect_cools_final_host_and_strips_signed_url_from_error() -> SourceJsResult<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let client = redirect_client(address)?;
        let server = async {
            for response in [
                "302 Found\r\nLocation: http://cdn.example.org/private?ticket=secret",
                "429 Too Many Requests\r\nRetry-After: 60",
            ] {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                    line.clear();
                }
                let reply = format!(
                    "HTTP/1.1 {response}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                );
                reader.get_mut().write_all(reply.as_bytes()).await?;
            }
            SourceJsResult::Ok(())
        };
        let request = client.fetch_script("http://api.example.org/start");
        let (result, fixture) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(request, server)
        })
        .await
        .map_err(|_| SourceJsError::Timeout("redirect"))?;
        fixture?;
        assert!(
            matches!(result, Err(SourceJsError::Http(ref e)) if e.url().is_none() && e.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS))
        );
        assert!(!format!("{result:?}").contains("secret"));
        assert_eq!(
            client.diagnostics_snapshot().recent[0].host,
            "cdn.example.org"
        );
        assert!(matches!(
            client.fetch_script("http://cdn.example.org/next").await,
            Err(SourceJsError::RateLimited { .. })
        ));
        drop(
            client
                .controls
                .acquire("api.example.org".into(), RequestLane::Api)
                .await?,
        );
        Ok(())
    }

    #[tokio::test]
    async fn cooldown_preserves_429_and_blocks_the_next_request_across_lanes() -> SourceJsResult<()>
    {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = HttpClient::for_loopback(listener.local_addr()?)?;
        let server = async {
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            reader.get_mut().write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await?;
            SourceJsResult::Ok(())
        };
        let url = "https://Example.org/private?token=secret";
        let headers = HashMap::new();
        let (response, ()) = tokio::try_join!(
            client.send_request("GET", url, &headers, None, false),
            server
        )?;
        assert_eq!(response.status, 429);
        assert!(client.clone().is_rate_limited());
        assert!(!client.with_isolated_cookies()?.is_rate_limited());
        tokio::select! {
            result = client.send_request("GET", "https://example.org/page", &headers, None, true) => {
                assert!(matches!(result, Err(SourceJsError::RateLimited { host, retry_after_secs: 41..=42 }) if host == "example.org"));
            }
            _ = listener.accept() => panic!("second request reached server"),
        }
        assert!(matches!(
            client.fetch_script(url).await,
            Err(SourceJsError::RateLimited { .. })
        ));
        let stats = client.diagnostics_snapshot();
        assert_eq!(
            (stats.total_requests, stats.rate_limited_rejections),
            (1, 2)
        );
        assert_eq!(stats.recent[0].status, 429);
        assert_eq!(stats.recent[0].host, "example.org");
        assert!(!stats.recent[0].is_media);
        Ok(())
    }

    #[test]
    fn cookies_respect_domain_and_host_scope() -> SourceJsResult<()> {
        let client = HttpClient::new()?;
        let base = "https://a.example.org/path";
        let sibling = "https://b.example.org/";
        let local = Cookie {
            name: "local".into(),
            value: "one".into(),
            domain: None,
        };
        let shared = Cookie {
            name: "shared".into(),
            value: "two=".into(),
            domain: Some(".example.org".into()),
        };
        client.set_cookies(base, &[local, shared])?;
        assert_eq!(client.get_cookies(base)?.len(), 2);
        let cookies = client.get_cookies(sibling)?;
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].domain.as_deref(), Some("example.org"));
        assert_eq!(cookies[0].value, "two=");
        assert_eq!(client.get_cookies("https://otherexample.org")?.len(), 0);
        client.delete_cookies(sibling)?;
        assert_eq!(client.get_cookies(sibling)?.len(), 0);
        assert_eq!(client.get_cookies(base)?.len(), 1);
        client.clear_all_cookies()?;
        assert!(client.get_cookies(base)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn fetch_text_retries_once_on_transient_503() -> SourceJsResult<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = HttpClient::for_loopback(listener.local_addr()?)?;
        let server = async {
            for reply in [
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
            ] {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                    line.clear();
                }
                reader.get_mut().write_all(reply.as_bytes()).await?;
            }
            SourceJsResult::Ok(())
        };
        let url = "https://catalog.example/index.json";
        let ((body, origin), ()) = tokio::try_join!(client.fetch_script_with_origin(url), server)?;
        assert_eq!(origin, url);
        assert_eq!(body, "ok");
        assert_eq!(client.diagnostics_snapshot().total_requests, 2);
        Ok(())
    }

    #[tokio::test]
    async fn get_retries_dropped_connection_and_post_does_not() -> SourceJsResult<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let client = HttpClient::for_loopback(listener.local_addr()?)?;
        let get_attempts = Arc::new(AtomicUsize::new(0));
        let post_attempts = Arc::new(AtomicUsize::new(0));
        let get_counter = get_attempts.clone();
        let post_counter = post_attempts.clone();
        let server = async move {
            // 1. First attempt of GET: read headers then drop socket without replying.
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            get_counter.fetch_add(1, Ordering::SeqCst);
            drop(reader);

            // 2. Retry of GET must arrive on a fresh connection and succeed.
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            line.clear();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            get_counter.fetch_add(1, Ordering::SeqCst);
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 7\r\n\r\nretried",
                )
                .await?;
            drop(reader);

            // 3. POST hits an abruptly closed connection and must NOT trigger a second accept.
            let (socket, _) = listener.accept().await?;
            post_counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
            SourceJsResult::Ok(())
        };
        let requests = async {
            let headers = HashMap::new();
            let res = client
                .send_request("GET", "https://api.example/retry", &headers, None, false)
                .await?;
            assert_eq!(res.status, 200);
            assert!(matches!(res.body, HttpBody::Text(ref t) if t == "retried"));
            let post = client
                .send_request(
                    "POST",
                    "https://api.example/mutate",
                    &headers,
                    Some(b"payload".to_vec()),
                    false,
                )
                .await;
            assert!(post.is_err());
            SourceJsResult::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(server, requests)
        })
        .await
        .map_err(|_| SourceJsError::Timeout("retry test"))??;
        assert_eq!(get_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(post_attempts.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
