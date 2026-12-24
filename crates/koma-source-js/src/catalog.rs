use crate::{HttpClient, SourceJsError, SourceJsResult};
use koma_core::SourceCatalogEntry;
use serde::Deserialize;

pub const VENERA_OFFICIAL_INDEX_URL: &str =
    "https://raw.githubusercontent.com/venera-app/venera-configs/main/index.json";
const RAW: &str = "https://raw.githubusercontent.com/venera-app/venera-configs/main/";
const MIRROR: &str = "https://cdn.jsdelivr.net/gh/venera-app/venera-configs@main/";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    name: String,
    key: String,
    file_name: String,
    version: String,
    description: Option<String>,
}

pub fn parse_venera_index(
    json: &str,
    base_raw_url: &str,
) -> SourceJsResult<Vec<SourceCatalogEntry>> {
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

pub async fn fetch_venera_catalog(http: &HttpClient) -> SourceJsResult<Vec<SourceCatalogEntry>> {
    http.fetch_catalog(VENERA_OFFICIAL_INDEX_URL).await
}

pub async fn fetch_source_script(http: &HttpClient, url: &str) -> SourceJsResult<String> {
    http.fetch_script(url).await
}

impl HttpClient {
    pub async fn fetch_catalog(&self, index_url: &str) -> SourceJsResult<Vec<SourceCatalogEntry>> {
        let json = self.fetch_script(index_url).await?;
        let base = url::Url::parse(index_url)?.join(".")?;
        parse_venera_index(&json, base.as_str())
    }

    pub async fn fetch_script(&self, url: &str) -> SourceJsResult<String> {
        match (self.fetch_text(url).await, url.strip_prefix(RAW)) {
            (Err(err), Some(path)) => {
                eprintln!("GitHub source download failed, trying jsDelivr: {err}");
                self.fetch_text(&format!("{MIRROR}{path}")).await
            }
            (result, _) => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn official_index() -> SourceJsResult<()> {
        let items = parse_venera_index(
            r#"[{"name":"Demo","fileName":"demo.js","key":"d","version":"1.0.1"}]"#,
            MIRROR,
        )?;
        assert_eq!(items[0].download_url, format!("{MIRROR}demo.js"));
        assert_eq!(items[0].description, None);
        Ok(())
    }
}
