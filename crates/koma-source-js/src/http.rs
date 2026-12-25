use crate::{SourceJsError, SourceJsResult};
use encoding_rs::{Encoding, UTF_8};
use reqwest::{
    Client, Method, Response,
    cookie::{CookieStore, Jar},
    header::{CONTENT_TYPE, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use url::Url;

#[derive(Debug, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
struct Scope {
    name: String,
    host: String,
    path: String,
    domain: bool,
}

impl Scope {
    fn matches(&self, host: &str) -> bool {
        self.host == host
            || (self.domain
                && host
                    .strip_suffix(&self.host)
                    .is_some_and(|prefix| prefix.ends_with('.')))
    }
}

// The Jar handles expiry, Secure, path matching and redirects. Track scopes
// separately because Jar exposes only the Cookie request header, not deletion.
#[derive(Default)]
struct Cookies(Mutex<CookieState>);

#[derive(Default)]
struct CookieState {
    jar: Jar,
    scopes: HashSet<Scope>,
}

impl Cookies {
    fn state(&self) -> std::sync::MutexGuard<'_, CookieState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl CookieStore for Cookies {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut state = self.state();
        for header in headers {
            let Ok(raw) = header.to_str() else { continue };
            let mut parts = raw.split(';');
            let Some((name, _)) = parts.next().and_then(|s| s.split_once('=')) else {
                continue;
            };
            let host = url.host_str().unwrap_or_default();
            let path = url
                .path()
                .rsplit_once('/')
                .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p });
            let mut scope = Scope {
                name: name.trim().into(),
                host: host.into(),
                path: path.into(),
                domain: false,
            };
            for part in parts {
                if let Some((k, v)) = part.trim().split_once('=') {
                    if k.eq_ignore_ascii_case("domain") {
                        scope.host = v.trim_start_matches('.').to_ascii_lowercase();
                        scope.domain = true;
                    } else if k.eq_ignore_ascii_case("path") && v.starts_with('/') {
                        v.clone_into(&mut scope.path);
                    }
                }
            }
            if scope.matches(host) {
                state.jar.add_cookie_str(raw, url);
                state.scopes.insert(scope);
            }
        }
    }
    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        self.state().jar.cookies(url)
    }
}

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    cookies: Arc<Cookies>,
    loopback: Option<SocketAddr>,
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
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(oversized());
    }
    // Also enforce the limit on decoded chunks for compressed or unannounced bodies.
    let mut bytes = Vec::new();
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
        let cookies = Arc::new(Cookies::default());
        let mut builder = Client::builder()
            .tls_backend_native()
            .timeout(Duration::from_secs(30))
            .cookie_provider(cookies.clone())
            .gzip(true)
            .brotli(true)
            .deflate(true);
        if loopback.is_some() {
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
        }
        Ok(Self {
            client: builder.build()?,
            cookies,
            loopback,
        })
    }

    fn target(&self, url: &str) -> SourceJsResult<Url> {
        let mut url = Url::parse(url)?;
        if let Some(addr) = self.loopback {
            let mut local = Url::parse(&format!("http://{addr}"))?;
            local.set_path(url.path());
            local.set_query(url.query());
            url = local;
        }
        Ok(url)
    }

    pub async fn send_request(
        &self,
        method: &str,
        url: &str,
        headers: &HashMap<String, String>,
        body: Option<Vec<u8>>,
        as_bytes: bool,
    ) -> SourceJsResult<HttpResponse> {
        let method = Method::from_bytes(method.to_uppercase().as_bytes())
            .map_err(|err| SourceJsError::Invalid(err.to_string()))?;
        let mut request = self.client.request(method, self.target(url)?);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let response = request.send().await?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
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

    pub(crate) async fn fetch_text(&self, url: &str) -> SourceJsResult<String> {
        let response = self
            .client
            .get(self.target(url)?)
            .send()
            .await?
            .error_for_status()?;
        read_text(response).await
    }

    pub fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> SourceJsResult<()> {
        let url = self.target(url)?;
        for c in cookies {
            let mut raw = format!("{}={}; Path=/", c.name, c.value);
            if let Some(domain) = c.domain.as_deref().filter(|d| !d.is_empty()) {
                raw.push_str("; Domain=");
                raw.push_str(domain);
            }
            let header = HeaderValue::from_str(&raw)
                .map_err(|err| SourceJsError::Invalid(err.to_string()))?;
            self.cookies
                .set_cookies(&mut std::iter::once(&header), &url);
        }
        Ok(())
    }

    pub fn get_cookies(&self, url: &str) -> SourceJsResult<Vec<Cookie>> {
        let url = self.target(url)?;
        let host = url.host_str().unwrap_or_default();
        let state = self.cookies.state();
        let Some(header) = state.jar.cookies(&url) else {
            return Ok(Vec::new());
        };
        let raw = header
            .to_str()
            .map_err(|err| SourceJsError::Invalid(err.to_string()))?;
        Ok(raw
            .split("; ")
            .filter_map(|pair| {
                let (name, value) = pair.split_once('=')?;
                let domain = state
                    .scopes
                    .iter()
                    .filter(|s| {
                        s.name == name && s.matches(host) && url.path().starts_with(&s.path)
                    })
                    .max_by_key(|s| s.path.len())
                    .map_or(host, |s| s.host.as_str());
                Some(Cookie {
                    name: name.into(),
                    value: value.into(),
                    domain: Some(domain.into()),
                })
            })
            .collect())
    }

    pub fn delete_cookies(&self, url: &str) -> SourceJsResult<()> {
        let url = self.target(url)?;
        let host = url.host_str().unwrap_or_default();
        let mut state = self.cookies.state();
        let CookieState { jar, scopes } = &mut *state;
        scopes.retain(|s| {
            if !s.matches(host) {
                return true;
            }
            let domain = if s.domain {
                format!("; Domain={}", s.host)
            } else {
                String::new()
            };
            jar.add_cookie_str(
                &format!("{}=; Max-Age=0; Path={}{domain}", s.name, s.path),
                &url,
            );
            false
        });
        Ok(())
    }

    pub fn clear_all_cookies(&self) {
        // Drop the entire per-worker jar, including cookies with custom paths.
        *self.cookies.state() = CookieState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        client.clear_all_cookies();
        assert!(client.get_cookies(base)?.is_empty());
        Ok(())
    }
}
