//! Emit one record per search action with its queries and text result links in provider order.

use super::Records;
use crate::ThreadTurnMetadataRecord;
use crate::ThreadTurnMetadataWebSearch;
use crate::ThreadTurnSearchLink;
use crate::WebSearchAction;
use crate::WebSearchItem;

pub(super) fn collect(search: WebSearchItem, records: &mut Records) {
    let (query, queries, viewed_url) = match search.action {
        Some(WebSearchAction::Search { query, queries }) => {
            (query, queries.unwrap_or_default(), None)
        }
        Some(WebSearchAction::OpenPage { url } | WebSearchAction::FindInPage { url, .. }) => {
            (None, vec![], url)
        }
        Some(WebSearchAction::Other) | None => (None, vec![search.query], None),
    };
    let links = search
        .results
        .into_iter()
        .flatten()
        .filter(|result| result["type"] == "text_result")
        .filter_map(|result| {
            let text = |key: &str| result[key].as_str().map(str::to_owned);
            Some(ThreadTurnSearchLink {
                url: text("url")?,
                title: text("title"),
            })
        })
        .collect();
    records.push(ThreadTurnMetadataRecord::WebSearch(
        ThreadTurnMetadataWebSearch {
            query,
            queries,
            viewed_url,
            links,
        },
    ));
}
