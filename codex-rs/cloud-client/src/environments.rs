//! Read Cloud environment configurations and workspace files for the bound account.

use crate::Client;
use crate::Error;
use crate::prewarm::DEFAULT_ENVIRONMENT_CONFIG_ID;
use codex_http_client::bounded_response_bytes;
use serde::Deserialize;
use std::collections::HashSet;
use std::time::Duration;

const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PAGE_BYTES: usize = 1024 * 1024;

/// A saved environment available to the current Cloud account.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SavedEnvironment {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub workspace_shared: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogEntry {
    #[serde(flatten)]
    environment: SavedEnvironment,
    status: String,
    latest_ready_version_id: Option<String>,
    version_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<CatalogEntry>,
    next_cursor: Option<String>,
}

impl Client {
    /// Read a bounded preview through the same policy-checked route as the desktop reader.
    /// The path and its workspace root are file URIs on the originating computer.
    pub async fn read_environment_file(
        &self,
        environment_id: &str,
        root: &str,
        path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        if matches!(environment_id, "" | "." | "..") {
            return Err(Error::FilePreviewUnavailable);
        }
        let mut url = self.model_catalog_url.clone();
        url.path_segments_mut()
            .map_err(|_| Error::InvalidEndpoint)?
            .clear()
            .extend(["v1", "environments", environment_id, "file"]);
        url.query_pairs_mut()
            .extend_pairs([("root", root), ("path", path)]);
        let response = self
            .http
            .current()
            .get(url)
            .headers(self.credentials.headers.clone())
            .header("x-openai-product-sku", "codex")
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|_| Error::FilePreviewUnavailable)?;
        if response.status() != http::StatusCode::OK {
            return Err(Error::FilePreviewUnavailable);
        }
        let bytes =
            bounded_response_bytes(response, max_bytes)
                .await
                .map_err(|error| match error {
                    codex_http_client::TransportError::ResponseTooLarge { .. } => {
                        Error::FilePreviewTooLarge
                    }
                    _ => Error::FilePreviewUnavailable,
                })?;
        Ok(bytes.into())
    }

    /// Fetch both personal and workspace environments through the authenticated picker API.
    pub async fn list_saved_environments(&self) -> Result<Vec<SavedEnvironment>, Error> {
        tokio::time::timeout(CATALOG_TIMEOUT, async {
            let mut environments = self.list_saved_environment_scope("user").await?;
            environments.extend(self.list_saved_environment_scope("workspace").await?);
            let mut seen = HashSet::new();
            environments.retain(|environment| seen.insert(environment.id.clone()));
            Ok(environments)
        })
        .await
        .map_err(|_| Error::EnvironmentCatalogUnavailable)?
    }

    async fn list_saved_environment_scope(
        &self,
        scope: &str,
    ) -> Result<Vec<SavedEnvironment>, Error> {
        let mut url = self.model_catalog_url.clone();
        url.set_path("/v2/environment-configs");
        let mut configs = Vec::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            url.set_query(None);
            {
                let mut query = url.query_pairs_mut();
                query.extend_pairs([("scope", scope), ("limit", "100"), ("omitDraft", "true")]);
                if let Some(cursor) = cursor.as_deref() {
                    query.append_pair("cursor", cursor);
                }
            }
            let response = self
                .http
                .current()
                .get(url.clone())
                .headers(self.credentials.headers.clone())
                .header("x-openai-product-sku", "codex")
                .send()
                .await
                .and_then(codex_http_client::HttpResponse::error_for_status)
                .map_err(|_| Error::EnvironmentCatalogUnavailable)?;
            let body = bounded_response_bytes(response, MAX_PAGE_BYTES)
                .await
                .map_err(|_| Error::EnvironmentCatalogUnavailable)?;
            let page: Page =
                serde_json::from_slice(&body).map_err(|_| Error::EnvironmentCatalogUnavailable)?;
            configs.extend(page.data.into_iter().filter_map(|entry| {
                let mut config = entry.environment;
                config.workspace_shared = scope == "workspace";
                (entry.version_revision.is_some_and(|revision| revision > 1)
                    && entry.latest_ready_version_id.is_some()
                    && matches!(entry.status.as_str(), "ready" | "pending" | "failed")
                    && !config.id.is_empty()
                    && config.id != DEFAULT_ENVIRONMENT_CONFIG_ID
                    && !config.name.trim().is_empty())
                .then_some(config)
            }));
            let Some(next_cursor) = page.next_cursor else {
                return Ok(configs);
            };
            if !seen_cursors.insert(next_cursor.clone()) {
                return Err(Error::EnvironmentCatalogUnavailable);
            }
            cursor = Some(next_cursor);
        }
    }
}
