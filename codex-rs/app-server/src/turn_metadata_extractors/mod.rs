//! Derives ordered facts from one projected item. Unsupported items leave the turn unavailable.

use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadTurnMetadataRecord;
use codex_app_server_protocol::UserInput;

mod web_search;

// Each independently mergeable extractor contributes one bit to the cache format.
pub(crate) const FORMAT: i64 = 2048;

type Records = Vec<ThreadTurnMetadataRecord>;

pub(super) fn extract(item: ThreadItemPayload, in_summary: bool) -> Option<Records> {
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
