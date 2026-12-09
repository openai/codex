//! Derives ordered facts from one projected item. Unsupported items leave the turn unavailable.

use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataRecord;

mod attachments;
mod images;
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
        ThreadItemPayload::Reasoning { summary, .. } if summary.iter().all(String::is_empty) => {}
        ThreadItemPayload::Sleep(_) => {}
        _ => return None,
    }
    Some(records)
}

#[cfg(test)]
#[path = "extraction_tests.rs"]
mod tests;
