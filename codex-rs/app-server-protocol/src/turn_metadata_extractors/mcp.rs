//! Keeps each MCP call together with its provider credits and ordered resource occurrences.

use crate::McpToolCallStatus;
use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataExternalResource as Resource;
use crate::ThreadTurnMetadataMcpToolCall;
use crate::ThreadTurnMetadataRecord;
use crate::ThreadTurnMetadataResourceActivity as Activity;
use crate::ThreadTurnProviderCredit;
use crate::ThreadTurnToolCard;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::Records;
use super::pages;
use super::tool_cards;

const RESOURCE_ACTIVITIES: &str = "openai/resourceActivities";

/// An absent extraction means the turn cannot be summarized safely.
pub(super) enum CardExtraction {
    Card(Box<ThreadTurnToolCard>),
    NoCard,
}

impl From<ThreadTurnToolCard> for CardExtraction {
    fn from(card: ThreadTurnToolCard) -> Self {
        Self::Card(Box::new(card))
    }
}

pub(super) fn collect(item: ThreadItemPayload, records: &mut Records) -> Option<()> {
    let ThreadItemPayload::McpToolCall {
        plugin_id,
        server,
        tool,
        arguments,
        result,
        error,
        status,
        mcp_app_ui,
        mcp_app_resource_uri,
        app_context,
        ..
    } = &item
    else {
        return None;
    };
    if server.trim().is_empty()
        || tool.trim().is_empty()
        || (*status == McpToolCallStatus::Completed && (result.is_none() || error.is_some()))
        || *status == McpToolCallStatus::InProgress
    {
        return None;
    }
    let result = result.as_deref();
    let receipt = Receipt::new(server, result, status);
    let connector = app_context
        .as_ref()
        .filter(|_| server == "codex_apps")
        .map(|app| app.connector_id.as_str());
    let providers = match receipt.meta.get("openai/toolSource") {
        _ if receipt.error => Some(vec![]),
        Some(source) if connector.is_some() => Some(provider_credits(source)?),
        _ => None,
    };
    // Desktop reads Sources from the outer result, even on a nested proxy error.
    let declared = receipt.outer_meta.get(RESOURCE_ACTIVITIES);
    let resources = resources(tool, status, result, declared)?;
    let context_uri = app_context
        .as_ref()
        .and_then(|app| app.resource_uri.as_deref());
    let (stored_uri, requires_full_item) = display(
        &receipt,
        connector,
        context_uri,
        mcp_app_ui.as_ref().map(|ui| ui.resource_uri.as_str()),
        mcp_app_resource_uri.as_deref(),
    )?;
    // The hosted task card needs the original assignment and child turn.
    let requires_full_item = requires_full_item
        || (server == "cloud_asb_thread_management"
            && tool == "create_thread"
            && plugin_id.is_none()
            && app_context.is_none());
    let site_schedule = if server == "codex_apps" {
        connector == Some("connector_20205bf7d4e99a89d7154bb849718324")
            && app_context.as_ref()?.action_name.as_deref() == Some("create_schedule")
    } else {
        plugin_id.as_deref() == Some("sites@openai-curated-remote")
            && matches!(tool.as_str(), "create_schedule" | "sites_create_schedule")
    };
    let resource_uri = stored_uri.or(context_uri);
    let extraction = if requires_full_item {
        CardExtraction::NoCard
    } else if site_schedule {
        tool_cards::site_schedule(receipt.structured)?.into()
    } else if server == "codex_app"
        && matches!(
            tool.as_str(),
            "create_thread"
                | "automation_update"
                | "request_environment_input"
                | "finalize_environment"
        )
    {
        let texts = text_blocks(receipt.content).filter_map(Value::as_str);
        super::native::card(tool, arguments, texts, /*success*/ true)?.into()
    } else if matches!(server.as_str(), "node_repl" | "cua_repl") {
        tool_cards::browser(receipt.meta, arguments)?.into()
    } else if let Some(action) = pages::action(server, tool, app_context.as_ref(), resource_uri) {
        pages::card(action, arguments, &receipt)?
    } else {
        let site = tool_cards::is_site(server, tool, resource_uri);
        let drive = tool_cards::is_drive(server)
            || tool_cards::is_drive(tool)
            || plugin_id.as_deref().is_some_and(tool_cards::is_drive);
        match (site, drive) {
            // Full history can show both a deployment and a Drive source.
            (true, true) => return None,
            (true, false) => tool_cards::site(receipt.structured, arguments)?.into(),
            (false, true) => tool_cards::drive(result?)?,
            (false, false) => CardExtraction::NoCard,
        }
    };
    let card = match extraction {
        CardExtraction::Card(card) => Some(card),
        CardExtraction::NoCard => None,
    };
    records.push(ThreadTurnMetadataRecord::McpToolCall(
        ThreadTurnMetadataMcpToolCall {
            server: server.clone(),
            tool: tool.clone(),
            app_context: app_context.clone(),
            plugin_id: plugin_id.clone(),
            resource_uri: stored_uri.map(str::to_owned),
            requires_full_item,
            card,
            providers,
            has_explicit_resource_activities: declared.is_some(),
            resources,
        },
    ));
    Some(())
}

pub(super) fn text_blocks(content: &[Value]) -> impl Iterator<Item = &Value> {
    content
        .iter()
        .filter(|part| part["type"] == "text")
        .map(|part| &part["text"])
}

pub(super) fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

pub(super) struct Receipt<'a> {
    outer_structured: &'a Value,
    outer_meta: &'a Value,
    pub meta: &'a Value,
    pub structured: &'a Value,
    pub content: &'a [Value],
    pub error: bool,
}
impl<'a> Receipt<'a> {
    fn new(
        server: &str,
        result: Option<&'a crate::McpToolCallResult>,
        status: &McpToolCallStatus,
    ) -> Self {
        let outer_structured = result
            .and_then(|r| r.structured_content.as_ref())
            .unwrap_or(&Value::Null);
        let outer_meta = result.and_then(|r| r.meta.as_ref()).unwrap_or(&Value::Null);
        let mut structured = outer_structured;
        let mut meta = outer_meta;
        let mut content = result.map(|r| r.content.as_slice()).unwrap_or_default();
        let mut error = false;
        if server == "codex_apps" {
            if let Some(blocks) = structured["content"].as_array()
                && let Some(is_error) = structured["isError"].as_bool()
                && let Some(inner_meta) = structured.get("meta")
                && let Some(inner) = structured.get("structuredContent")
            {
                content = blocks;
                error = is_error;
                structured = inner;
                if !inner_meta.is_null() {
                    meta = inner_meta;
                }
            }
            error |= structured["error"].is_string()
                && structured["error_code"].is_string()
                && structured["error_data"]["type"] == "mcp_tool_execution_error"
                && structured["error_data"]["result"]["isError"] == true;
        }
        Self {
            structured,
            meta,
            content,
            outer_structured,
            outer_meta,
            error: error || *status == McpToolCallStatus::Failed,
        }
    }
}

pub(super) fn web_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn display<'a>(
    receipt: &Receipt<'a>,
    connector: Option<&str>,
    context_uri: Option<&'a str>,
    ui_uri: Option<&'a str>,
    legacy_uri: Option<&'a str>,
) -> Option<(Option<&'a str>, bool)> {
    let meta = receipt.outer_meta;
    let template = [meta, receipt.meta].into_iter().find_map(|m| {
        m["ui"]["resourceUri"]
            .as_str()
            .or_else(|| m["ui/resourceUri"].as_str())
            .or_else(|| m["openai/outputTemplate"].as_str())
    });
    let inline = meta["openai/inline-resources"].as_object();
    let company_pages = receipt.outer_structured["company_pages"].as_array();
    // Connector routing paths alone don't identify a widget. A result template does.
    let requires_full_item = receipt.error
        || inline.is_some_and(|rows| {
            rows.values().any(|row| {
                row["mimeType"] == "application/vnd.openai.citation+json"
                    && row.get("value").is_some()
            })
        })
        || (connector == Some("connector_openai_findata")
            && company_pages.is_some_and(|pages| !pages.is_empty()))
        || ui_uri.is_some()
        || meta["openai/widgetSessionId"].is_string()
        || receipt.meta["openai/widgetSessionId"].is_string()
        || template.is_some()
        || legacy_uri.is_some_and(|uri| !uri.starts_with('/') && !uri.starts_with("connectors://"));
    let resource_uri = ui_uri.or(context_uri).or(legacy_uri).or(template);
    let stored_uri = resource_uri.filter(|uri| Some(*uri) != context_uri);
    if [stored_uri, context_uri]
        .into_iter()
        .flatten()
        .filter_map(|uri| Url::parse(uri).ok())
        .any(|url| url.scheme() == "data" || !url.username().is_empty() || url.password().is_some())
    {
        return None;
    }
    Some((stored_uri, requires_full_item))
}

fn resources(
    tool: &str,
    status: &McpToolCallStatus,
    result: Option<&crate::McpToolCallResult>,
    declared: Option<&Value>,
) -> Option<Vec<Resource>> {
    let mut resources = match declared {
        _ if *status == McpToolCallStatus::Failed => Vec::new(),
        Some(value) if value["version"] == 1 => {
            Vec::<Resource>::deserialize(&value["resources"]).ok()?
        }
        Some(_) => return None,
        None => legacy_resources(tool, &result?.content)?,
    };
    for resource in &mut resources {
        if resource.id.trim().is_empty() || resource.activities.is_empty() {
            return None;
        }
        resource.url = web_url(&resource.url)?.into();
        resource.activities.sort_unstable();
        resource.activities.dedup();
    }
    Some(resources)
}

fn provider_credits(source: &Value) -> Option<Vec<ThreadTurnProviderCredit>> {
    let value = &source["providers"];
    if source["version"] != 1 || value.as_array()?.len() > 32 {
        return None;
    }
    let mut credits = Vec::<ThreadTurnProviderCredit>::deserialize(value).ok()?;
    // Desktop validates attribution. Keep unsafe icon URLs out of the cache.
    for credit in &mut credits {
        credit.icons = credit.icons.take().filter(|icons| {
            icons.len() <= 8
                && icons.iter().all(|icon| {
                    icon.src.len() <= 16_384
                        && web_url(&icon.src).is_some_and(|url| url.scheme() == "https")
                        && matches!(icon.theme.as_deref(), None | Some("light" | "dark"))
                })
        });
    }
    Some(credits)
}

fn legacy_resources(tool: &str, content: &[Value]) -> Option<Vec<Resource>> {
    let mut comparable = String::new();
    for c in tool.trim().chars() {
        if c.is_ascii_alphanumeric() {
            comparable.push(c.to_ascii_lowercase());
        } else if !comparable.ends_with('-') {
            comparable.push('-');
        }
    }
    let read = comparable == "notion-fetch";
    let pages = comparable.ends_with("notion-create-pages");
    let figma = comparable.ends_with("figma-create-new-file");
    if !read && !pages && !figma {
        return Some(vec![]);
    }
    let activity = if read {
        Activity::Read
    } else {
        Activity::Created
    };
    let resource = |id, url, title| Resource {
        id,
        url,
        title,
        mime_type: None,
        activities: vec![activity],
    };
    for value in
        text_blocks(content).filter_map(|text| serde_json::from_str::<Value>(text.as_str()?).ok())
    {
        if read && value["metadata"]["type"] == "page" {
            let url = text(&value["url"])?;
            let id = text(&value["id"]).unwrap_or_else(|| url.clone());
            return Some(vec![resource(id, url, Some(text(&value["title"])?))]);
        }
        if pages && let Some(rows) = value["pages"].as_array() {
            return rows
                .iter()
                .map(|page| {
                    let id = text(&page["id"])?;
                    let url = text(&page["url"])?;
                    Some(resource(id, url, Some(text(&page["properties"]["title"])?)))
                })
                .collect();
        }
        if figma && let Some(url) = text(&value["file_url"]) {
            let title = if let Some(message) = value.get("message") {
                let message = message.as_str()?.strip_prefix("File \"")?;
                let (title, end) = message.rsplit_once("\" created successfully")?;
                if !matches!(end, "" | ".") {
                    return None;
                }
                Some(title.trim().to_owned()).filter(|s| !s.is_empty())
            } else {
                None
            };
            return Some(vec![resource(text(&value["file_key"])?, url, title)]);
        }
    }
    Some(vec![])
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
