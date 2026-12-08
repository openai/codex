//! Derives ordered facts from one projected item. Unsupported items leave the turn unavailable.

use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataRecord;
use crate::UserInput;

mod web_search;

/// Version of the shared extraction rules; each extractor contributes one bit.
pub const FORMAT: i64 = 4096;

type Records = Vec<ThreadTurnMetadataRecord>;

/// Derive ordered metadata records, or return `None` when the item cannot be represented.
pub fn extract(item: ThreadItemPayload, in_summary: bool) -> Option<Vec<ThreadTurnMetadataRecord>> {
    if item.id().is_empty() {
        return None;
    }
    let mut records = Vec::new();
    match item {
        ThreadItemPayload::UserMessage { content, .. }
            if in_summary
                && content
                    .iter()
                    .all(|item| matches!(item, UserInput::Text { .. })) => {}
        ThreadItemPayload::WebSearch(search) => web_search::collect(search, &mut records),
        ThreadItemPayload::Reasoning { summary, .. } if summary.iter().all(String::is_empty) => {}
        ThreadItemPayload::Sleep(_) => {}
        _ => return None,
    }
    Some(records)
}

#[cfg(test)]
#[path = "extraction_tests.rs"]
mod tests;
