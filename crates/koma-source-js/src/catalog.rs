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
    let base = base_raw_url.trim_end_matches('/');
    entries
        .into_iter()
        .map(|e| {
            if e.key.is_empty()
                || !std::path::Path::new(&e.file_name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("js"))
                || e.file_name.contains(['/', '\\', '?', '#', '%'])
            {
                return Err(SourceJsError::Invalid(
                    "invalid catalog key or filename".into(),
                ));
            }
            Ok(SourceCatalogEntry {
                catalog_url: catalog.to_string(),
                download_url: format!("{base}/{}", e.file_name),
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
        let index = catalog_url(index_url)?;
        let json = self.fetch_script(index_url).await?;
        let mut entries = parse_venera_index(&json, index.join(".")?.as_str())?;
        for entry in &mut entries {
            entry.catalog_url = index.to_string();
        }
        Ok(entries)
    }

    pub async fn fetch_script(&self, url: &str) -> SourceJsResult<String> {
        catalog_url(url)?;
        self.fetch_text(url).await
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
