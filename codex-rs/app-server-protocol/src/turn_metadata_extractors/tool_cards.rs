//! Keep display fields from hosted tools. Private arguments and result bodies stay in history.

use super::mcp::CardExtraction;
use super::mcp::text;
use crate::BrowserHistory;
use crate::BrowserTab;
use crate::BrowserUseSurface;
use crate::ThreadTurnToolCard as Card;
use crate::ToolSurface;
use crate::WebMcpCall;
use crate::WebMcpCallKind;
use serde::Deserialize;
use serde_json::Value;

/// Pages and Sites share the same result envelopes. A malformed first payload still wins.
pub(super) fn payload(value: &Value) -> &Value {
    let result = &value["result"];
    [
        &value["structuredContent"],
        &value["structured_content"],
        &result["structuredContent"],
        &result["structured_content"],
        result,
    ]
    .into_iter()
    .find(|v| !v.is_null())
    .unwrap_or(value)
}

fn label(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(super) fn is_drive(name: &str) -> bool {
    let words = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty());
    words
        .clone()
        .zip(words.skip(1))
        .any(|(a, b)| a.eq_ignore_ascii_case("google") && b.eq_ignore_ascii_case("drive"))
}

pub(super) fn drive(call: &crate::McpToolCallResult) -> Option<CardExtraction> {
    // Desktop reads Drive sources from the outer result, even for proxy calls.
    let result = call.structured_content.as_ref().unwrap_or(&Value::Null);
    // Sources use the first URL. Final answers can link to any alias.
    let mut urls = Vec::new();
    for key in [
        "documentUrl",
        "document_url",
        "fileUrl",
        "file_url",
        "presentationUrl",
        "presentation_url",
        "spreadsheetUrl",
        "spreadsheet_url",
        "display_url",
        "url",
        "webViewLink",
        "web_view_link",
    ] {
        let value = &result[key];
        if let Value::String(url) = value
            && !urls.contains(url)
        {
            urls.push(web_url(value)?);
        }
    }
    if urls.is_empty() {
        return Some(CardExtraction::NoCard);
    }
    Some(
        Card::Drive {
            urls,
            title: [
                &result["title"],
                &result["display_title"],
                &result["name"],
                &result["properties"]["title"],
            ]
            .into_iter()
            .find_map(label),
            mime_type: label(&result["mimeType"]).or_else(|| label(&result["mime_type"])),
        }
        .into(),
    )
}

pub(super) fn is_site(server: &str, tool: &str, uri: Option<&str>) -> bool {
    const BUNDLED: &str = "/connector_20205bf7d4e99a89d7154bb849718324/implicit_link::connector_20205bf7d4e99a89d7154bb849718324/";
    (server == "codex_apps" && (tool.starts_with("sites.") || tool.starts_with("sites_")))
        || uri.is_some_and(|uri| {
            uri.starts_with(BUNDLED)
                || uri.starts_with("/sites/")
                || uri.starts_with("connectors://sites/")
        })
}

pub(super) fn site_schedule(result: &Value) -> Option<Card> {
    if result["success"] != true || !result["automation"].is_object() {
        return None;
    }
    // Deserialize only display fields. The full automation also contains its private prompt.
    let mut automation = crate::SiteAutomation::deserialize(&result["automation"]).ok()?;
    if automation.id.trim().is_empty() || automation.title.trim().is_empty() {
        return None;
    }
    if let Some(times) = &mut automation.next_run_times {
        // Desktop validates the entire list before displaying its first entry.
        for time in times.iter() {
            if time.as_bytes().get(10) != Some(&b'T')
                || time.ends_with('z')
                || time.get(17..19) == Some("60")
                || chrono::DateTime::parse_from_rfc3339(time).is_err()
            {
                return None;
            }
        }
        times.truncate(1);
        if times.is_empty() {
            automation.next_run_times = None;
        }
    }
    Some(Card::SiteSchedule { automation })
}

pub(super) fn site(result: &Value, arguments: &Value) -> Option<Card> {
    let site = payload(result);
    let publication = site_fields(site)?;
    let deployment = if site["deployment"].is_object() {
        Some(site_fields(&site["deployment"])?)
    } else {
        None
    };
    Some(Card::Site {
        project_id: arguments
            .get("project_id")
            .filter(|_| publication.project_id.is_none())
            .and_then(text),
        receipt: Box::new(crate::SiteReceipt {
            publication,
            deployment,
            schedule_suggestion: site.get("schedule_suggestion").and_then(schedule),
        }),
    })
}

// A null suggestion clears a previous one. Invalid suggestions leave it untouched.
// Setup retrieves the prompt by source item ID. Desktop counts UTF-16 code units.
fn schedule(value: &Value) -> Option<Option<crate::SiteScheduleSuggestion>> {
    if value.is_null() {
        return Some(None);
    }
    let title = value["title"].as_str()?.trim();
    let prompt = value["prompt"].as_str()?.trim();
    let schedule = &value["schedule"];
    ((1..=200).contains(&title.encode_utf16().count())
        && (1..=8000).contains(&prompt.encode_utf16().count())
        && (schedule.is_null() || (1..=1000).contains(&schedule.as_str()?.encode_utf16().count())))
    .then(|| {
        Some(crate::SiteScheduleSuggestion {
            title: title.to_owned(),
            schedule: text(schedule),
        })
    })
}

fn site_fields(site: &Value) -> Option<crate::SitePublication> {
    site.as_object()?;
    let url = |key: &str| match &site[key] {
        value @ Value::String(_) => web_url(value).map(Some),
        _ => Some(None),
    };
    let connection = &site["mcp_connection"];
    Some(crate::SitePublication {
        project_id: text(&site["project_id"]),
        id: text(&site["id"]),
        version_id: text(&site["version_id"]),
        r#type: text(&site["type"]),
        updated_at: text(&site["updated_at"]),
        kind: text(&site["kind"]),
        status: text(&site["status"]),
        slug: text(&site["slug"]),
        title: text(&site["title"]),
        is_current: site["is_current"].as_bool(),
        is_async_publication: site["is_async_publication"].as_bool(),
        has_mcp: site
            .get("has_mcp")
            .filter(|v| v.is_null() || v.is_boolean())
            .map(Value::as_bool),
        current_live_url: url("current_live_url")?,
        current_preview_url: url("current_preview_url")?,
        deployment_url: url("deployment_url")?,
        url: url("url")?,
        error: (!site["error"].is_null()).then_some(true),
        mcp_connection: (connection.is_object()
            && (connection["plugin_id"].is_null()
                || connection["plugin_id"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())))
        .then_some(crate::SiteMcpConnection {}),
    })
}

pub(super) fn browser(meta: &Value, arguments: &Value) -> Option<Card> {
    let source = &meta["codex/toolSurface"];
    let mut page_url = None;
    let surface = match source["kind"].as_str() {
        Some("browserUse") => {
            let string = |key: &str| source.get(key).map(String::deserialize).transpose().ok();
            let mut surface = BrowserUseSurface {
                backend: string("backend")?,
                browser_family: string("browserFamily")?,
                extension_instance_id: string("extensionInstanceId")?,
                browser_id: None,
                history: None,
                session_ended: source
                    .get("sessionEnded")
                    .map(bool::deserialize)
                    .transpose()
                    .ok()?,
                open_tabs: None,
                // Drop a malformed list as a whole to preserve disclosure indices.
                web_mcp_calls: source["webMcpCalls"]
                    .as_array()
                    .and_then(|calls| calls.iter().map(web_mcp_call).collect()),
            };
            let history = &source["history"];
            if let Some(id) = source["browserId"].as_str().filter(|id| !id.is_empty())
                && history["browser_id"] == id
                && matches!(
                    (source["backend"].as_str(), history["provider"].as_str()),
                    (Some("iab"), Some("iab")) | (Some("chrome"), Some("chrome" | "edge"))
                )
            {
                // Inline frames and handoffs require the full item.
                if !history["handoff"].is_null()
                    || (history["screenshot"] == true && source["screenshot"]["canPersist"] == true)
                {
                    return None;
                }
                surface.browser_id = Some(id.to_owned());
                surface.history = Some(BrowserHistory::deserialize(history).ok()?);
            }
            // A reported empty tab list closes the session's earlier observations.
            if let Some(tabs) = source.get("openTabs") {
                let tabs = Vec::<BrowserTab>::deserialize(tabs).ok()?;
                for tab in &tabs {
                    for url in tab.url.iter().chain(&tab.favicon_url) {
                        super::mcp::web_url(url)?;
                    }
                }
                surface.open_tabs = Some(tabs);
            }
            if let Some(url) = meta["browser_use"]
                .get("url")
                .or_else(|| source["screenshot"].get("pageUrl"))
            {
                page_url = Some(web_url(url)?);
            }
            Some(ToolSurface::BrowserUse(Box::new(surface)))
        }
        Some("computerUse") => Some(ToolSurface::ComputerUse {
            app: Deserialize::deserialize(&source["app"]).ok()?,
        }),
        None if source.is_null() => None,
        _ => return None,
    };
    let title = match &surface {
        None => label(&arguments["title"]),
        Some(ToolSurface::BrowserUse(browser)) if browser.browser_id.is_some() => {
            label(&arguments["title"])
        }
        Some(_) => None,
    };
    Some(Card::BrowserTool {
        title,
        surface,
        page_url,
        computer_use_chrome: meta["codex/computerUseChrome"] == true,
    })
}

fn web_url(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    super::mcp::web_url(raw)?;
    Some(raw.to_owned())
}

fn web_mcp_call(call: &Value) -> Option<WebMcpCall> {
    let name = call["name"].as_str()?;
    let kind = match call["kind"].as_str()? {
        "listTools" if name == "webmcp_list_tools" => WebMcpCallKind::ListTools,
        "invokeTool" if !name.trim().is_empty() => WebMcpCallKind::InvokeTool,
        _ => return None,
    };
    let invoke = kind == WebMcpCallKind::InvokeTool;
    for (key, value) in call.as_object()? {
        match key.as_str() {
            "sourceHostname" if !value.is_string() || value == "" => return None,
            "title" | "description" | "outputJson" if !value.is_string() => return None,
            "readOnlyHint" | "hasDetails" if !value.is_boolean() => return None,
            "outputTruncated" if value != true => return None,
            "inputJson" if invoke && !value.is_string() => return None,
            "inputTruncated" if invoke && value != true => return None,
            _ => {}
        }
    }
    Some(WebMcpCall {
        kind,
        name: name.to_owned(),
        title: text(&call["title"]),
        source_hostname: text(&call["sourceHostname"]),
        has_details: (invoke && call["inputJson"].is_string()) || call["outputJson"].is_string(),
    })
}
