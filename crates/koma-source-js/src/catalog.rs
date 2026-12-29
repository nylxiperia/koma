use crate::{HttpClient, SourceJsError, SourceJsResult};
use koma_core::SourceCatalogEntry;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    name: String,
    key: String,
    file_name: String,
    version: String,
    description: Option<String>,
}

fn catalog_url(input: &str) -> SourceJsResult<url::Url> {
    let url = url::Url::parse(input)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(SourceJsError::Invalid("invalid catalog URL".into()));
    }
    Ok(url)
}

/// Catalog entries are single filenames resolved against the index directory.
pub fn matches_catalog_origin(index: &str, script: &str) -> bool {
    let (Ok(index), Ok(script)) = (catalog_url(index), catalog_url(script)) else {
        return false;
    };
    index
        .join(".")
        .is_ok_and(|base| script.join(".").is_ok_and(|dir| dir == base))
}

pub fn parse_venera_index(
    json: &str,
    base_raw_url: &str,
) -> SourceJsResult<Vec<SourceCatalogEntry>> {
    let catalog = catalog_url(base_raw_url)?;
    let entries: Vec<Entry> = serde_json::from_str(json.trim_start_matches('\u{feff}'))?;
    entries
        .into_iter()
        .map(|e| {
            if e.key.is_empty()
                || !std::path::Path::new(&e.file_name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
                || e.file_name.contains(['/', '\\', '?', '#', '%', ':'])
                || e.file_name
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(SourceJsError::Invalid(
                    "invalid catalog key or filename".into(),
                ));
            }
            Ok(SourceCatalogEntry {
                catalog_url: catalog.to_string(),
                download_url: catalog.join(&e.file_name)?.to_string(),
                key: e.key,
                name: e.name,
                file_name: e.file_name,
                description: e.description,
                version: e.version,
            })
        })
        .collect()
}

pub async fn fetch_source_script(http: &HttpClient, url: &str) -> SourceJsResult<String> {
    http.fetch_script(url).await
}

impl HttpClient {
    pub async fn fetch_catalog(&self, index_url: &str) -> SourceJsResult<Vec<SourceCatalogEntry>> {
        let (json, final_url) = self.fetch_script_with_origin(index_url).await?;
        parse_venera_index(&json, &final_url)
    }

    pub async fn fetch_script(&self, url: &str) -> SourceJsResult<String> {
        self.fetch_script_with_origin(url)
            .await
            .map(|(text, _)| text)
    }

    /// Return the effective URL so callers can verify the origin after redirects.
    pub async fn fetch_script_with_origin(&self, url: &str) -> SourceJsResult<(String, String)> {
        catalog_url(url)?;
        let (text, final_url) = self.fetch_text_with_origin(url).await?;
        catalog_url(&final_url)?;
        Ok((text, final_url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_credentials_are_rejected_before_fetch_or_join() {
        for url in [
            "https://name@host/",
            "https://:pass@host/",
            "https://name:pass@host/",
        ] {
            assert!(parse_venera_index("[]", url).is_err());
        }
    }

    #[test]
    fn filenames_cannot_change_scheme_or_hide_whitespace() {
        for name in [
            "x y.js",
            "x\tb.js",
            "\u{2003}x.js",
            "x\u{7f}.js",
            "https:evil.js",
            "../evil.js",
        ] {
            let data = serde_json::json!([{"name":"X", "fileName":name, "key":"x", "version":"1"}]);
            assert!(
                parse_venera_index(&data.to_string(), "https://host/catalog/index.json").is_err()
            );
        }
    }

    #[test]
    fn parses_index_entries() -> SourceJsResult<()> {
        let base = "https://example.invalid/catalog/";
        let items = parse_venera_index(
            r#"[{"name":"Demo","fileName":"demo.js","key":"d","version":"1.0.1"}]"#,
            base,
        )?;
        assert_eq!(items[0].download_url, format!("{base}demo.js"));
        assert_eq!(items[0].description, None);
        Ok(())
    }
}
