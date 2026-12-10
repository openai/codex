//! Derives ordered facts from one projected item. Unsupported items leave the turn unavailable.
//! Keep the combined records smaller than their source item apart from minor encoding overhead.

use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataRecord;

mod activity;
mod agents;
mod attachments;
pub(crate) mod file_edits;
mod images;
mod mcp;
mod native;
mod pages;
mod tool_cards;
mod web_search;

/// Storage format shared by compatible records. Use a new tag for incompatible record semantics.
pub const FORMAT: i64 = 4096;

type Records = Vec<ThreadTurnMetadataRecord>;

/// Derive ordered metadata records, or return `None` when the item cannot be represented.
pub fn extract(item: ThreadItemPayload, in_summary: bool) -> Option<Vec<ThreadTurnMetadataRecord>> {
    if item.id().is_empty() {
        return None;
    }
    let mut records = Vec::new();
    match item {
        ThreadItemPayload::UserMessage {
            content, client_id, ..
        } => {
            attachments::collect(content, client_id, in_summary, &mut records)?;
        }
        ThreadItemPayload::WebSearch(search) => web_search::collect(search, &mut records),
        ThreadItemPayload::ImageGeneration(image) => images::collect(image, &mut records),
        item @ (ThreadItemPayload::SubAgentActivity { .. }
        | ThreadItemPayload::CollabAgentToolCall { .. }) => {
            agents::collect(item, &mut records)?;
        }
        item @ ThreadItemPayload::McpToolCall { .. } => mcp::collect(item, &mut records)?,
        item @ ThreadItemPayload::DynamicToolCall { .. } => records.push(native::dynamic(item)?),
        item => activity::collect(item, &mut records)?,
    }
    Some(records)
}

#[cfg(test)]
#[path = "extraction_tests.rs"]
mod tests;
