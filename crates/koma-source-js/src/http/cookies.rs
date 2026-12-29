use super::HttpClient;
use crate::{SourceJsError, SourceJsResult, bridge::InstalledState};
use cookie_store::{CookieDomain, CookieExpiration, CookieStore as Jar, RawCookie};
use koma_core::COOKIE_STORE_KEY;
use reqwest::{cookie::CookieStore, header::HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Mutex, MutexGuard};
use time::OffsetDateTime;
use url::Url;

#[derive(Debug, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct CookieInput {
    name: String,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct PersistedCookie {
    name: String,
    value: String,
    host: String,
    path: String,
    domain_scope: bool,
    secure: bool,
    #[serde(default)]
    http_only: bool,
    expires_unix: Option<i64>,
}

impl PersistedCookie {
    fn snapshot_jar(jar: &Jar) -> Vec<Self> {
        let mut entries: Vec<_> = jar.iter_unexpired().filter_map(Self::snapshot).collect();
        entries.sort();
        entries
    }

    fn snapshot(cookie: &cookie_store::Cookie<'_>) -> Option<Self> {
        Some(Self {
            name: cookie.name().into(),
            value: cookie.value().into(),
            host: cookie.domain.as_cow()?.into_owned(),
            path: (&cookie.path).into(),
            domain_scope: matches!(cookie.domain, CookieDomain::Suffix(_)),
            secure: cookie.secure().unwrap_or(false),
            http_only: cookie.http_only().unwrap_or(false),
            expires_unix: match cookie.expires {
                CookieExpiration::SessionEnd => None,
                CookieExpiration::AtUtc(at) => Some(at.unix_timestamp()),
            },
        })
    }

    fn restore(self, jar: &mut Jar) -> Option<()> {
        let url = Url::parse(&format!("https://{}/", self.host)).ok()?;
        if url.host_str()? != self.host || !self.path.starts_with('/') {
            return None;
        }
        let mut raw = raw_cookie(&self.name, &self.value).ok()?;
        raw.set_path(self.path);
        raw.set_secure(self.secure);
        raw.set_http_only(self.http_only);
        if self.domain_scope {
            raw.set_domain(self.host);
        }
        if let Some(timestamp) = self.expires_unix {
            let expires = OffsetDateTime::from_unix_timestamp(timestamp).ok()?;
            if expires <= OffsetDateTime::now_utc() {
                return None;
            }
            raw.set_expires(expires);
        }
        insert(jar, &raw, &url).ok()?;
        Some(())
    }
}

// Check the normalized scope on every ingress, including legacy snapshots.
fn insert(jar: &mut Jar, raw: &RawCookie<'_>, url: &Url) -> SourceJsResult<()> {
    let rejected = || {
        SourceJsError::Invalid(format!(
            "Cookie \"{}\" 的域名无效或与请求主机不匹配。",
            raw.name()
        ))
    };
    let cookie = cookie_store::Cookie::try_from_raw_cookie(raw, url).map_err(|_| rejected())?;
    if matches!(&cookie.domain, CookieDomain::Suffix(domain) if !domain.trim_matches('.').contains('.'))
    {
        return Err(rejected());
    }
    jar.insert(cookie.into_owned(), url)
        .map_err(|_| rejected())?;
    Ok(())
}

fn raw_cookie(name: &str, value: &str) -> SourceJsResult<RawCookie<'static>> {
    if name.is_empty()
        || name.contains([';', '='])
        || value.contains(';')
        || HeaderValue::from_str(&format!("{name}={value}")).is_err()
    {
        return Err(SourceJsError::Invalid("Cookie 名称或值无效。".into()));
    }
    Ok(RawCookie::new(name.to_owned(), value.to_owned()))
}

fn remove_domain(jar: &mut Jar, url: &Url) {
    let keys: Vec<_> = jar
        .iter_any()
        .filter(|c| c.domain.matches(url))
        .filter_map(|c| {
            Some((
                c.domain.as_cow()?.into_owned(),
                String::from(&c.path),
                c.name().to_owned(),
            ))
        })
        .collect();
    for (host, path, name) in keys {
        jar.remove(&host, &path, &name);
    }
}

// An isolated init cannot see live credentials. Remember explicit deletions
// even when there was no matching cookie in the candidate jar.
enum Deletion {
    Domain(Url),
    Key(String, String, String),
}

#[derive(Default)]
struct Writer {
    state: Option<InstalledState>,
    deletions: Option<Vec<Deletion>>,
    last_persisted: Option<Vec<PersistedCookie>>,
}

#[derive(Default)]
pub(super) struct Cookies {
    jar: Mutex<Jar>,
    writer: Mutex<Writer>,
}

impl Cookies {
    fn jar(&self) -> MutexGuard<'_, Jar> {
        self.jar
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn writer(&self) -> MutexGuard<'_, Writer> {
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // All mutations take the writer before the jar. Readers can continue
    // using the jar during storage I/O.
    fn persist_live(&self, writer: &mut Writer) -> SourceJsResult<()> {
        let Some(state) = writer.state.as_ref() else {
            return Ok(());
        };
        let snapshot = PersistedCookie::snapshot_jar(&self.jar());
        if writer.last_persisted.as_ref() == Some(&snapshot) {
            return Ok(());
        }
        Self::persist(state, &snapshot)?;
        writer.last_persisted = Some(snapshot);
        Ok(())
    }

    fn persist(state: &InstalledState, snapshot: &[PersistedCookie]) -> SourceJsResult<()> {
        if snapshot.is_empty() {
            state.store.delete_data(&state.id.0, COOKIE_STORE_KEY)
        } else {
            state.store.save_data(
                &state.id.0,
                COOKIE_STORE_KEY,
                &serde_json::to_value(snapshot)?,
            )
        }
        .map_err(|e| SourceJsError::Invalid(e.to_string()))
    }

    fn reload(&self, state: &InstalledState) -> SourceJsResult<()> {
        let saved = state
            .store
            .load_data(&state.id.0, COOKIE_STORE_KEY)
            .map_err(|e| SourceJsError::Invalid(e.to_string()))?;
        *self.jar() = Self::restore(saved);
        Ok(())
    }

    fn restore(saved: Option<Value>) -> Jar {
        let mut jar = Jar::default();
        if let Some(Value::Array(entries)) = saved {
            for entry in entries {
                if let Ok(cookie) = serde_json::from_value::<PersistedCookie>(entry) {
                    cookie.restore(&mut jar);
                }
            }
        }
        jar
    }
}

impl CookieStore for Cookies {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut writer = self.writer();
        let mut changed = false;
        {
            let mut jar = self.jar();
            for header in headers {
                if let Ok(text) = header.to_str()
                    && let Ok(raw) = RawCookie::parse(text)
                {
                    if let Some(deletions) = &mut writer.deletions
                        && let Ok(cookie) = cookie_store::Cookie::try_from_raw_cookie(&raw, url)
                        && let Some(host) = cookie.domain.as_cow()
                        && cookie.is_expired()
                    {
                        deletions.push(Deletion::Key(
                            host.into_owned(),
                            (&cookie.path).into(),
                            cookie.name().into(),
                        ));
                    }
                    changed |= insert(&mut jar, &raw, url).is_ok();
                }
            }
        }
        if changed && self.persist_live(&mut writer).is_err() {
            eprintln!("无法保存漫画源 Cookie。");
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let mut header = String::new();
        for (name, value) in self.jar().get_request_values(url) {
            if !header.is_empty() {
                header.push_str("; ");
            }
            header.push_str(name);
            header.push('=');
            header.push_str(value);
        }
        if header.is_empty() {
            return None;
        }
        let mut value = HeaderValue::from_str(&header).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

impl HttpClient {
    pub(crate) fn restore_cookies(
        &self,
        state: &InstalledState,
        candidate: bool,
    ) -> SourceJsResult<()> {
        let active = self.active();
        let mut writer = active.cookies.writer();
        active.cookies.reload(state)?;
        writer.state = Some(state.clone());
        writer.deletions = candidate.then(Vec::new);
        writer.last_persisted = Some(PersistedCookie::snapshot_jar(&active.cookies.jar()));
        Ok(())
    }

    pub(crate) fn commit_candidate<E: From<SourceJsError>>(
        &self,
        live: Option<Value>,
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let active = self.active();
        let mut writer = active.cookies.writer();
        if let (Some(saved), Some(deletions), Some(state)) =
            (live, &writer.deletions, &writer.state)
        {
            let mut merged = Cookies::restore(Some(saved));
            for deletion in deletions {
                match deletion {
                    Deletion::Domain(url) => remove_domain(&mut merged, url),
                    Deletion::Key(host, path, name) => {
                        merged.remove(host, path, name);
                    }
                }
            }
            // Insertion replaces only the matching (domain, path, name).
            for cookie in PersistedCookie::snapshot_jar(&active.cookies.jar()) {
                cookie.restore(&mut merged);
            }
            let merged_snapshot = PersistedCookie::snapshot_jar(&merged);
            Cookies::persist(state, &merged_snapshot)?;
            commit()?;
            *active.cookies.jar() = merged;
            writer.last_persisted = Some(merged_snapshot);
        } else {
            commit()?;
        }
        writer.deletions = None;
        Ok(())
    }

    pub(crate) fn detach_cookies(&self) {
        let active = self.active();
        let mut writer = active.cookies.writer();
        writer.state.take();
        writer.last_persisted = None;
        active.cookies.jar().clear();
    }

    pub(crate) fn retire_on_commit<T, E>(
        &self,
        commit: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let active = self.active();
        let mut writer = active.cookies.writer();
        let result = commit()?;
        writer.state.take();
        writer.last_persisted = None;
        active.cookies.jar().clear();
        Ok(result)
    }

    pub fn set_cookies(&self, url: &str, cookies: &[Cookie]) -> SourceJsResult<()> {
        let inputs: Vec<_> = cookies
            .iter()
            .map(|c| CookieInput {
                name: c.name.clone(),
                value: Some(Value::String(c.value.clone())),
                domain: c.domain.clone(),
                path: None,
            })
            .collect();
        self.set_js_cookies(url, &inputs)
    }

    pub(crate) fn set_js_cookies(&self, url: &str, cookies: &[CookieInput]) -> SourceJsResult<()> {
        let url = self.target(Url::parse(url)?)?;
        let active = self.active();
        let mut writer = active.cookies.writer();
        let mut staged = active.cookies.jar().clone();
        let mut changed = false;
        for input in cookies {
            let name = input.name.trim();
            if name.is_empty() {
                return Err(SourceJsError::Invalid("Cookie 名称不能为空。".into()));
            }
            let value = match &input.value {
                Some(Value::String(value)) => value.clone(),
                Some(value @ (Value::Number(_) | Value::Bool(_))) => value.to_string(),
                None | Some(Value::Null) => {
                    if staged
                        .get_request_values(&url)
                        .any(|(key, value)| key == name && !value.is_empty())
                    {
                        continue;
                    }
                    return Err(SourceJsError::Invalid(format!(
                        "Cookie \"{name}\" 缺少有效值，站点未返回登录凭证，请检查账号密码或登录接口。"
                    )));
                }
                _ => {
                    return Err(SourceJsError::Invalid(format!(
                        "Cookie \"{name}\" 的值必须是字符串、数字或布尔值。"
                    )));
                }
            };
            let mut raw = raw_cookie(name, &value)?;
            raw.set_path(
                input
                    .path
                    .as_deref()
                    .filter(|p| p.starts_with('/'))
                    .unwrap_or("/")
                    .to_owned(),
            );
            if let Some(domain) = input.domain.as_ref().filter(|d| !d.is_empty()) {
                raw.set_domain(domain.clone());
            }
            insert(&mut staged, &raw, &url)?;
            changed = true;
        }
        if changed {
            let snapshot = PersistedCookie::snapshot_jar(&staged);
            if let Some(state) = writer.state.as_ref()
                && writer.last_persisted.as_ref() != Some(&snapshot)
            {
                Cookies::persist(state, &snapshot)?;
                writer.last_persisted = Some(snapshot);
            }
            *active.cookies.jar() = staged;
        }
        Ok(())
    }

    pub fn get_cookies(&self, url: &str) -> SourceJsResult<Vec<Cookie>> {
        let url = self.target(Url::parse(url)?)?;
        Ok(self
            .active()
            .cookies
            .jar()
            .matches(&url)
            .into_iter()
            .map(|c| Cookie {
                name: c.name().into(),
                value: c.value().into(),
                domain: c.domain.as_cow().map(std::borrow::Cow::into_owned),
            })
            .collect())
    }

    pub fn delete_cookies(&self, url: &str) -> SourceJsResult<()> {
        let url = self.target(Url::parse(url)?)?;
        let active = self.active();
        let mut writer = active.cookies.writer();
        {
            let mut jar = active.cookies.jar();
            remove_domain(&mut jar, &url);
            if let Some(deletions) = &mut writer.deletions {
                deletions.push(Deletion::Domain(url));
            }
        }
        active.cookies.persist_live(&mut writer)
    }

    pub fn clear_all_cookies(&self) -> SourceJsResult<()> {
        let mut active = self
            .active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Drain the old writer and permanently disconnect in-flight responses.
        let previous = std::mem::take(&mut *active);
        let state = previous.cookies.writer().state.take();
        previous.cookies.jar().clear();
        let mut writer = active.cookies.writer();
        writer.state = state;
        active.cookies.persist_live(&mut writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retirement_holds_the_writer_through_commit_and_preserves_jar_on_rollback()
    -> SourceJsResult<()> {
        let client = HttpClient::new()?;
        let url = "https://example.org/";
        let session = serde_json::from_value(json!({"name":"session","value":"active"}))?;
        client.set_js_cookies(url, &[session])?;
        let cookies = client.active().cookies.clone();
        let commit = |result| {
            client.retire_on_commit(|| {
                assert!(matches!(
                    cookies.writer.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                result
            })
        };
        assert!(commit(Err(SourceJsError::Stopped)).is_err());
        assert_eq!(client.get_cookies(url)?[0].value, "active");
        assert!(cookies.writer.try_lock().is_ok());
        commit(Ok(()))?;
        assert!(client.get_cookies(url)?.is_empty());
        Ok(())
    }

    #[test]
    fn http_only_round_trip_and_legacy_snapshot() -> SourceJsResult<()> {
        let url = Url::parse("https://example.org/")?;
        let mut jar = Jar::default();
        insert(
            &mut jar,
            &RawCookie::parse("session=secret; HttpOnly")
                .map_err(|e| SourceJsError::Invalid(e.to_string()))?,
            &url,
        )?;
        let mut saved = serde_json::to_value(PersistedCookie::snapshot(jar.matches(&url)[0]))?;
        jar.clear();
        serde_json::from_value::<PersistedCookie>(saved.clone())?.restore(&mut jar);
        assert_eq!(jar.matches(&url)[0].http_only(), Some(true));
        if let Some(fields) = saved.as_object_mut() {
            fields.remove("http_only");
        }
        assert!(!serde_json::from_value::<PersistedCookie>(saved)?.http_only);
        Ok(())
    }

    #[test]
    fn single_label_domains_rejected_on_every_ingress() -> SourceJsResult<()> {
        let client = HttpClient::new()?;
        let url = Url::parse("https://example.com/")?;
        for domain in ["com", ".com"] {
            let input =
                serde_json::from_value(json!({"name":"session","value":"bad","domain":domain}))?;
            assert!(client.set_js_cookies(url.as_str(), &[input]).is_err());
            let header = HeaderValue::from_str(&format!("session=bad; Domain={domain}"))
                .map_err(|e| SourceJsError::Invalid(e.to_string()))?;
            client
                .active()
                .cookies
                .set_cookies(&mut std::iter::once(&header), &url);
        }
        let saved: PersistedCookie = serde_json::from_value(json!({
            "name":"session","value":"bad","host":"com","path":"/","domain_scope":true,"secure":false
        }))?;
        assert!(saved.restore(&mut client.active().cookies.jar()).is_none());
        assert!(client.get_cookies(url.as_str())?.is_empty());
        let local = serde_json::from_value(json!({"name":"local","value":"ok"}))?;
        client.set_js_cookies("https://com/", &[local])?;
        assert_eq!(client.get_cookies("https://com/")?.len(), 1);
        assert!(client.get_cookies("https://other.com/")?.is_empty());
        Ok(())
    }

    #[test]
    fn empty_cookie_is_not_a_missing_value_fallback() -> SourceJsResult<()> {
        let client = HttpClient::new()?;
        let set = |input| {
            client.set_js_cookies("https://example.org/", &[serde_json::from_value(input)?])
        };
        set(json!({"name":"session","value":""}))?;
        assert!(set(json!({"name":"session"})).is_err());
        assert!(set(json!({"name":"session","value":null})).is_err());
        Ok(())
    }

    #[test]
    fn js_cookie_values_and_paths() -> SourceJsResult<()> {
        let client = HttpClient::new()?;
        let url = "https://example.org/";
        let set = |input| client.set_js_cookies(url, &[serde_json::from_value(input)?]);
        for invalid in [json!({"name":"TSID"}), json!({"name":"TSID","value":null})] {
            assert!(matches!(set(invalid), Err(SourceJsError::Invalid(message))
                if message.contains("TSID") && message.contains("缺少有效值") && !message.contains("missing field")));
        }
        for invalid in [
            json!({"name":" "}),
            json!({"name":"a","value":{}}),
            json!({"name":"b","value":[]}),
        ] {
            assert!(matches!(set(invalid), Err(SourceJsError::Invalid(_))));
        }
        set(json!({"name":" count ","value":42,"path":"/read"}))?;
        set(json!({"name":"flag","value":true,"path":"invalid"}))?;
        set(json!({"name":"token","value":"abc"}))?;
        let root = client.get_cookies(url)?;
        assert_eq!(root.len(), 2);
        assert!(root.iter().any(|c| c.name == "token" && c.value == "abc"));
        assert!(root.iter().any(|c| c.name == "flag" && c.value == "true"));
        assert!(
            client
                .get_cookies("https://example.org/read/1")?
                .iter()
                .any(|c| c.name == "count" && c.value == "42")
        );
        Ok(())
    }
}
