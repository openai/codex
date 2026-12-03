//! Emits each query and link separately in provider order.

use super::Records;
use codex_app_server_protocol::ThreadTurnMetadataRecord;
use codex_app_server_protocol::ThreadTurnMetadataWebSearch;
use codex_app_server_protocol::ThreadTurnSearchLink;
use codex_app_server_protocol::WebSearchAction;
use codex_app_server_protocol::WebSearchItem;

pub(super) fn collect(search: WebSearchItem, records: &mut Records) {
    let mut emit = |query, queries, viewed_url, links| {
        records.push(ThreadTurnMetadataRecord::WebSearch(
            ThreadTurnMetadataWebSearch {
                query,
                queries,
                viewed_url,
                links,
            },
        ));
    };
    match search.action {
        Some(WebSearchAction::Search { query, queries }) => {
            let mut queries = queries.unwrap_or_default().into_iter();
            emit(query, queries.next().into_iter().collect(), None, vec![]);
            for entry in queries {
                emit(None, vec![entry], None, vec![]);
            }
        }
        Some(WebSearchAction::OpenPage { url } | WebSearchAction::FindInPage { url, .. }) => {
            emit(None, vec![], url, vec![]);
        }
        Some(WebSearchAction::Other) | None => emit(None, vec![search.query], None, vec![]),
    }
    for result in search.results.into_iter().flatten() {
        let text = |key: &str| result[key].as_str().map(str::to_owned);
        if let Some(url) = text("url") {
            let link = ThreadTurnSearchLink {
                url,
                title: text("title"),
            };
            emit(None, vec![], None, vec![link]);
        }
    }
}
