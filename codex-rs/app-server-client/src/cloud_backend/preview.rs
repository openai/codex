//! Reads a bounded display-only transcript independently of the live attachment worker.
//! Preview data never establishes an attachment or authorizes sending a message.

use super::events;
use crate::cloud::CloudRequestHandle;
use codex_app_server_protocol::ThreadItem;
use codex_cloud_client::Client;
use codex_cloud_client::HistoryOrder;
use codex_cloud_client::HistoryQuery;
use codex_cloud_client::ListItemsRequest;
use color_eyre::eyre::Result;
use color_eyre::eyre::ensure;

pub(crate) async fn read_preview(
    client: &Client,
    handle: &CloudRequestHandle,
    thread_id: &str,
) -> Result<Vec<ThreadItem>> {
    let mut request = ListItemsRequest {
        thread_id: thread_id.to_owned(),
        turn_id: None,
        page: HistoryQuery {
            limit: Some(24),
            order: HistoryOrder::Descending,
            ..Default::default()
        },
    };
    // Tool-heavy turns may occupy entire pages. Look behind them without
    // turning speculative preloading into an unbounded history traversal.
    for _ in 0..4 {
        ensure!(
            handle.preview_login_is_current().await,
            "The Cloud account changed while reading history."
        );
        let page = client.list_items(&request).await?;
        // Keep the attached-history conversion and chronological transcript order.
        let items: Vec<_> = page
            .data
            .into_iter()
            .rev()
            .filter_map(|entry| {
                let mut item = events::item_summary(entry.summary?)?;
                item.started_at_ms = item.started_at_ms.or(entry.started_at_ms);
                item.completed_at_ms = item.completed_at_ms.or(entry.completed_at_ms);
                Some(item)
            })
            .collect();
        if !items.is_empty() || page.next_cursor.is_none() {
            ensure!(
                handle.preview_login_is_current().await,
                "The Cloud account changed while reading history."
            );
            return Ok(items);
        }
        ensure!(
            page.next_cursor != request.page.cursor,
            "Cloud history repeated its cursor."
        );
        request.page.cursor = page.next_cursor;
    }
    color_eyre::eyre::bail!("Recent Cloud history contains no displayable messages.");
}

#[cfg(test)]
#[path = "preview_tests.rs"]
pub(super) mod tests;
