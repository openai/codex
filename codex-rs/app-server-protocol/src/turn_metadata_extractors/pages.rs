//! Only confirmed Pages results can supply a resource or a title.

use super::mcp::CardExtraction;
use super::mcp::Receipt;
use super::mcp::text;
use super::tool_cards::payload;
use crate::McpToolCallAppContext;
use crate::ThreadTurnMetadataResourceActivity as Activity;
use crate::ThreadTurnToolCard;
use serde::Deserialize;
use serde_json::Value;

pub(super) fn action<'a>(
    server: &str,
    tool: &'a str,
    app: Option<&'a McpToolCallAppContext>,
    uri: Option<&'a str>,
) -> Option<&'a str> {
    let action = app.and_then(|a| a.action_name.as_deref()).unwrap_or(tool);
    let name = ["chatgpt_space.", "chatgpt_space_", "pages_"]
        .iter()
        .find_map(|prefix| action.strip_prefix(*prefix));
    if matches!(server, "pages" | "codex_apps")
        && app.is_none_or(|a| a.connector_id == "connector_openai_pages")
        && (server == "pages" || app.is_some() || name.is_some())
    {
        return Some(name.unwrap_or(action));
    }
    uri?.strip_prefix("/connector_openai_pages/implicit_link::connector_openai_pages/")
}

pub(super) fn card(tool: &str, args: &Value, receipt: &Receipt<'_>) -> Option<CardExtraction> {
    std::iter::once(receipt.structured)
        .chain(super::mcp::text_blocks(receipt.content))
        .find_map(|value| {
            let decoded = value.as_str().and_then(|s| serde_json::from_str(s).ok());
            let result = payload(decoded.as_ref().unwrap_or(value));
            page(tool, args, result)
        })
}

fn page(tool: &str, args: &Value, result: &Value) -> Option<CardExtraction> {
    let page_title = |page: &Value| {
        page["page_id"].as_str().filter(|s| !s.is_empty())?;
        Option::<String>::deserialize(&page["title"]).ok()
    };
    let metadata = &result["metadata"];
    let page_id = &args["page_id"];
    let (id, title, activity) = match tool {
        "create_space" => (
            &result["root_page_id"],
            Some(text(&result["name"])?),
            Activity::Created,
        ),
        "create_page" | "create_canvas" | "create_presentation" | "create_spreadsheet" => (
            &metadata["page_id"],
            page_title(metadata)?,
            Activity::Created,
        ),
        "move_page" => (
            &metadata["page_id"],
            page_title(metadata)?,
            Activity::Updated,
        ),
        "read_page" => {
            let content = &result["content"];
            if page_id != &content["page_id"] {
                return None;
            }
            let mut title = page_title(content)?;
            if result.get("metadata").is_some() {
                title = title.or(page_title(metadata)?);
            }
            (page_id, title, Activity::Read)
        }
        "read_page_changes" => {
            if page_id != &result["page_id"]
                || !result["through_sequence"].is_number()
                || result.get("truncated").is_some_and(|v| !v.is_boolean())
                || result.get("resync_required").is_some_and(|v| v != false)
            {
                return None;
            }
            let title = page_title(result)?.filter(|_| result["truncated"] != true);
            (page_id, title, Activity::Read)
        }
        "edit_page" | "patch_page" => {
            let operations = &args["operations"];
            let title_index = if let Some(rows) = result.get("operation_results") {
                // Results need not be in request order. An absent status is legacy success.
                let mut applied = false;
                let mut latest = None;
                for row in rows.as_array()? {
                    let index = usize::try_from(row["operation_index"].as_u64()?).ok()?;
                    if row["status"] == "rejected" {
                        continue;
                    }
                    if row.get("status").is_some_and(|s| s != "applied") {
                        return None;
                    }
                    applied = true;
                    if operations[index]["op"] == "set_title" {
                        latest = latest.max(Some(index));
                    }
                }
                if !applied {
                    return None;
                }
                latest
            } else {
                result["new_sequence"].as_number()?;
                operations
                    .as_array()
                    .and_then(|ops| ops.iter().rposition(|op| op["op"] == "set_title"))
            };
            let title = title_index.and_then(|i| text(&operations[i]["title"]));
            (page_id, title, Activity::Updated)
        }
        _ => return Some(CardExtraction::NoCard),
    };
    Some(
        ThreadTurnToolCard::Page {
            page_id: text(id).filter(|s| !s.is_empty())?,
            title,
            activity,
        }
        .into(),
    )
}
