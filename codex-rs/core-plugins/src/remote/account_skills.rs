//! Reads Cloud skill references from the authenticated Plugin Service catalog.

use super::RemotePluginCatalogError;
use super::RemotePluginServiceConfig;
use super::ensure_chatgpt_auth;
use super::is_valid_remote_plugin_id;
use super::send_and_decode;
use codex_config::types::McpServerTransportConfig;
use codex_login::CodexAuth;
use http::Method;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::time::Duration;
use url::Url;

#[cfg(test)]
#[path = "account_skills_tests.rs"]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSkill {
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub plugin_name: Option<String>,
}

pub fn is_cloud_skill_uri(uri: &str) -> bool {
    uri.starts_with("skill://")
        && uri.len() <= 1024
        && !uri.chars().any(|ch| {
            ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '(' | ')' | '\\')
        })
        && Url::parse(uri).is_ok_and(|url| {
            url.as_str() == uri
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.host_str().is_some_and(|host| {
                    let count = if host == "user" {
                        2
                    } else if is_valid_remote_plugin_id(host)
                        && ["plugin_", "Plugin_", "plugins_", "plugins~Plugin_"]
                            .into_iter()
                            .any(|prefix| {
                                host.strip_prefix(prefix).is_some_and(|id| !id.is_empty())
                            })
                    {
                        1
                    } else {
                        return false;
                    };
                    url.path_segments().is_some_and(|mut segments| {
                        (0..count)
                            .all(|_| segments.next().is_some_and(|segment| !segment.is_empty()))
                            && segments.next().is_none()
                    })
                })
        })
}

#[derive(Deserialize)]
struct Response {
    id: u32,
    result: ResourcePage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResourcePage {
    resources: Vec<Resource>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resource {
    uri: String,
    mime_type: Option<String>,
    description: Option<String>,
    #[serde(rename = "_meta")]
    meta: Option<ResourceMetadata>,
}

#[derive(Deserialize)]
struct ResourceMetadata {
    skill_name: Option<String>,
    plugin_id: Option<String>,
    plugin_name: Option<String>,
}

/// Lists available Cloud skills without fetching their bundles.
pub async fn fetch_cloud_account_skills(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<Vec<AccountSkill>, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(Some(auth))?;
    let hosted = codex_mcp::hosted_plugin_runtime_mcp_server_config(
        &config.chatgpt_base_url,
        Some(&config.product_sku),
        /*originator*/ None,
    );
    let McpServerTransportConfig::StreamableHttp {
        url, http_headers, ..
    } = hosted.transport
    else {
        return Err(RemotePluginCatalogError::UnexpectedResponse(
            "Expected an HTTP endpoint for the hosted skill catalog".to_string(),
        ));
    };
    let headers = http_headers.unwrap_or_default();
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut skills = Vec::new();
        let mut cursors = HashSet::new();
        let mut seen_uris = HashSet::new();
        let mut cursor = None;
        for id in 1..=20 {
            let mut params = json!({ "mimeType": "mcp/skill", "limit": 500 });
            if let Some(cursor) = cursor.as_ref() {
                params["cursor"] = json!(cursor);
            }
            let mut request = config
                .authenticated_request(Method::POST, &url, auth)
                .await
                .map_err(std::io::Error::other)
                .map_err(RemotePluginCatalogError::AuthToken)?
                .header("Accept", "application/json")
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "resources/list",
                    "params": params,
                }));
            for (name, value) in &headers {
                request = request.header(name.as_str(), value.as_str());
            }
            let response: Response = send_and_decode(request, &url).await?;
            if response.id != id {
                return Err(RemotePluginCatalogError::UnexpectedResponse(
                    "Account skill catalog response ID mismatch".to_string(),
                ));
            }
            for resource in response.result.resources {
                let Some(meta) = resource.meta else {
                    continue;
                };
                let Some(name) = meta.skill_name else {
                    continue;
                };
                if !is_cloud_skill_uri(&resource.uri) {
                    continue;
                }
                let plugin_name = if resource.uri.starts_with("skill://user/") {
                    None
                } else {
                    let Some((authority, _)) = resource
                        .uri
                        .strip_prefix("skill://")
                        .and_then(|path| path.split_once('/'))
                    else {
                        continue;
                    };
                    if resource.mime_type.as_deref() != Some("mcp/skill")
                        || meta.plugin_id.as_deref().is_some_and(|id| id != authority)
                    {
                        continue;
                    }
                    Some(
                        meta.plugin_name
                            .filter(|name| !name.trim().is_empty())
                            .unwrap_or_else(|| authority.to_string()),
                    )
                };
                if seen_uris.insert(resource.uri.clone()) {
                    skills.push(AccountSkill {
                        uri: resource.uri,
                        name,
                        description: resource.description,
                        plugin_name,
                    });
                }
            }
            let Some(next) = response.result.next_cursor else {
                return Ok(skills);
            };
            if next.is_empty() || !cursors.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }
        Err(RemotePluginCatalogError::UnexpectedResponse(
            "Account skill catalog pagination did not complete".to_string(),
        ))
    })
    .await
    .map_err(|_| {
        RemotePluginCatalogError::UnexpectedResponse("Account skill catalog timed out".to_string())
    })?
}
