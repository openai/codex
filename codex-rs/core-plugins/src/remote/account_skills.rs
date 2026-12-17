//! Lists Cloud skill completions and supplies bounded built-in skill files as text.

use super::RemotePluginCatalogError;
use super::RemotePluginServiceConfig;
use super::authenticated_request;
use super::ensure_chatgpt_auth;
use super::is_valid_remote_plugin_id;
use super::send_and_decode;
use codex_config::types::McpServerTransportConfig;
use codex_login::CodexAuth;
use http::Method;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::time::Duration;
use url::Url;

#[cfg(test)]
#[path = "account_skills_tests.rs"]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSkill {
    /// Canonical Cloud reference, when one is available.
    pub uri: Option<String>,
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
                    if host == "system" {
                        return url
                            .path()
                            .strip_prefix('/')
                            .and_then(|path| path.split_once('/'))
                            .and_then(|(id, name)| builtin_skill_uri(id, name))
                            .is_some_and(|canonical| canonical == uri);
                    }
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
    skill_id: Option<String>,
    plugin_id: Option<String>,
    plugin_name: Option<String>,
}

/// Each source can fail independently. A successful empty source clears its previous rows.
#[derive(Debug, Default)]
pub struct AccountSkillCatalog {
    /// Linked resources and the upload IDs they already cover.
    pub linked: Option<(Vec<AccountSkill>, HashSet<String>)>,
    /// Readable ChatGPT skills, including uploads that may also have a linked resource.
    pub chatgpt: Option<Vec<(String, AccountSkill)>>,
}

impl AccountSkillCatalog {
    pub fn is_complete(&self) -> bool {
        self.linked.is_some() && self.chatgpt.is_some()
    }

    /// Replace only verified sources. Deduplicate after merging so a link added or
    /// removed during a ChatGPT outage still takes effect.
    pub fn update(&mut self, fresh: Self) -> Vec<AccountSkill> {
        if fresh.linked.is_some() {
            self.linked = fresh.linked;
        }
        if fresh.chatgpt.is_some() {
            self.chatgpt = fresh.chatgpt;
        }
        let (mut skills, mut seen) = self.linked.clone().unwrap_or_default();
        for (id, skill) in self.chatgpt.iter().flatten() {
            if seen.insert(id.clone()) {
                skills.push(skill.clone());
            }
        }
        skills
    }
}

/// Lists available Cloud skills without fetching their bundles.
pub async fn fetch_cloud_account_skills(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<AccountSkillCatalog, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(Some(auth))?;
    let (linked, chatgpt) = tokio::join!(
        fetch_linked_skills(config, auth),
        tokio::time::timeout(Duration::from_secs(8), fetch_chatgpt_skills(config, auth)),
    );
    let Ok(Ok(chatgpt)) = chatgpt else {
        tracing::warn!("Could not refresh ChatGPT skills for the Cloud picker");
        return Ok(AccountSkillCatalog {
            linked: Some(linked?),
            chatgpt: None,
        });
    };
    let linked = linked
        .inspect_err(|_| {
            tracing::warn!("Could not refresh uploaded and plugin skills for the Cloud picker");
        })
        .ok();
    let mut rows = Vec::new();
    for skill in chatgpt.hazelnuts {
        if skill.is_readable() {
            let row = AccountSkill {
                uri: skill.builtin_uri(),
                name: skill.name,
                description: Some(skill.description),
                plugin_name: None,
            };
            rows.push((skill.id, row));
        }
    }
    Ok(AccountSkillCatalog {
        linked,
        chatgpt: Some(rows),
    })
}

async fn fetch_linked_skills(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<(Vec<AccountSkill>, HashSet<String>), RemotePluginCatalogError> {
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
        let mut skill_ids = HashSet::new();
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
                if !is_cloud_skill_uri(&resource.uri) || resource.uri.starts_with("skill://system/")
                {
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
                    if plugin_name.is_none()
                        && let Some(id) = meta.skill_id
                    {
                        skill_ids.insert(id);
                    }
                    skills.push(AccountSkill {
                        uri: Some(resource.uri),
                        name,
                        description: resource.description,
                        plugin_name,
                    });
                }
            }
            let Some(next) = response.result.next_cursor else {
                return Ok((skills, skill_ids));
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

#[derive(Deserialize)]
struct ChatGptSkillList {
    hazelnuts: Vec<ChatGptSkill>,
}

#[derive(Deserialize)]
struct ChatGptSkill {
    id: String,
    name: String,
    description: String,
    enabled: bool,
    permissions: Option<ChatGptSkillPermissions>,
    files: Option<BTreeMap<String, serde_json::Value>>,
}

const MAX_TOTAL_BYTES: usize = 256 * 1024;

impl ChatGptSkill {
    fn is_readable(&self) -> bool {
        self.enabled
            && self
                .permissions
                .as_ref()
                .is_none_or(|permissions| permissions.can_read != Some(false))
            && !self.id.is_empty()
            && is_valid_skill_name(&self.name)
    }

    fn builtin_uri(&self) -> Option<String> {
        let uri = builtin_skill_uri(&self.id, &self.name)?;
        let files = self.files.as_ref()?;
        if !self.is_readable() || !files.contains_key("SKILL.md") || files.len() > 64 {
            return None;
        }
        // Keep ordinary name completion for bundles that require workspace assets.
        let mut remaining = MAX_TOTAL_BYTES as u64;
        for (path, metadata) in files {
            if path.len() > 512
                || path.chars().any(char::is_control)
                || !matches!(
                    path.rsplit('.').next()?,
                    "md" | "txt"
                        | "py"
                        | "sh"
                        | "js"
                        | "ts"
                        | "mjs"
                        | "json"
                        | "yaml"
                        | "yml"
                        | "LICENSE"
                )
            {
                return None;
            }
            remaining = remaining.checked_sub(metadata["length"].as_u64().unwrap_or_default())?;
        }
        Some(uri)
    }
}

fn is_valid_skill_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn builtin_skill_uri(id: &str, name: &str) -> Option<String> {
    (id.strip_prefix("system_")
        .is_some_and(|suffix| !suffix.is_empty())
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && is_valid_skill_name(name))
    .then(|| format!("skill://system/{id}/{name}"))
}

/// Refreshes installed skills and returns every selected built-in file supplied as text.
/// No partial result is returned when a file is unavailable, oversized or not UTF-8.
pub async fn fetch_cloud_builtin_skill_files(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    uris: &[String],
) -> Result<Vec<String>, RemotePluginCatalogError> {
    // Older Cloud runtimes truncate the middle of entries longer than 4,000 bytes.
    // Reserve room for the file label in each part.
    const PART_BYTES: usize = 3000;
    let invalid = || {
        RemotePluginCatalogError::UnexpectedResponse(
            "Built-in skill selection or files are unavailable or exceed the text limits"
                .to_string(),
        )
    };
    if uris.is_empty() {
        return Ok(Vec::new());
    }
    if uris.len() > 16 {
        return Err(invalid());
    }
    let auth = ensure_chatgpt_auth(Some(auth))?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let catalog = fetch_chatgpt_skills(config, auth).await?;
        let mut files = Vec::new();
        let mut remaining = MAX_TOTAL_BYTES;
        let mut file_count = 0;
        for uri in uris {
            let skill = catalog
                .hazelnuts
                .iter()
                .find(|skill| skill.builtin_uri().as_ref() == Some(uri))
                .ok_or_else(invalid)?;
            let paths = skill.files.as_ref().ok_or_else(invalid)?;
            file_count += paths.len();
            if file_count > 64 {
                return Err(invalid());
            }
            let url = format!(
                "{}/hazelnuts/{}/files/download",
                config.chatgpt_base_url.trim_end_matches('/'),
                skill.id
            );
            for path in paths.keys() {
                let request = authenticated_request(config, Method::POST, &url, auth)
                    .await?
                    .json(&json!({"path": path}));
                let body = read_skill_response(request, &url, remaining).await?;
                remaining -= body.len();
                let mut content = std::str::from_utf8(&body).map_err(|_| invalid())?;
                let mut part = 1;
                loop {
                    let (chunk, tail) = content.split_at(content.floor_char_boundary(PART_BYTES));
                    let text = format!(
                        "Built-in skill {} file {path} (text part {part}):\n{chunk}",
                        skill.name
                    );
                    files.push(text);
                    if tail.is_empty() {
                        break;
                    }
                    content = tail;
                    part += 1;
                }
            }
        }
        Ok(files)
    })
    .await
    .map_err(|_| {
        RemotePluginCatalogError::UnexpectedResponse(
            "Built-in skill download timed out".to_string(),
        )
    })?
}

#[derive(Deserialize)]
struct ChatGptSkillPermissions {
    can_read: Option<bool>,
}

async fn fetch_chatgpt_skills(
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
) -> Result<ChatGptSkillList, RemotePluginCatalogError> {
    const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
    // Plugin Service remains the source of plugin skills and their canonical links.
    let url = format!(
        "{}/hazelnuts?scope=installed&include_plugin_skills=false&include_permissions=true",
        config.chatgpt_base_url.trim_end_matches('/'),
    );
    let request = authenticated_request(config, Method::GET, &url, auth)
        .await?
        .header("Accept", "application/json");
    let body = read_skill_response(request, &url, MAX_CATALOG_BYTES).await?;
    serde_json::from_slice(&body).map_err(|source| RemotePluginCatalogError::Decode { url, source })
}

async fn read_skill_response(
    request: codex_http_client::RequestBuilder,
    url: &str,
    limit: usize,
) -> Result<Vec<u8>, RemotePluginCatalogError> {
    let request_error = |source| RemotePluginCatalogError::Request {
        url: url.to_string(),
        source,
    };
    let mut response = request.send().await.map_err(request_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(RemotePluginCatalogError::UnexpectedStatus {
            url: url.to_string(),
            status,
            body: String::new(),
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if chunk.len() > limit - body.len() {
            return Err(RemotePluginCatalogError::UnexpectedResponse(
                "ChatGPT skill response is too large".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
