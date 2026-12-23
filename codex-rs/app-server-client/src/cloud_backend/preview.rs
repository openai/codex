//! Read bounded previews and referenced turns independently of the live attachment worker.
//! Reading history never establishes an attachment or authorizes sending a message.

use super::events;
use crate::cloud::CloudRequestHandle;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnsPage;
use codex_cloud_client::Client;
use codex_cloud_client::HistoryItem;
use codex_cloud_client::HistoryOrder;
use codex_cloud_client::HistoryQuery;
use codex_cloud_client::ListItemsRequest;
use codex_cloud_client::ListTurnsRequest;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use color_eyre::eyre::Result;
use color_eyre::eyre::ensure;

// Both requests use newest-first pagination. Render items within each turn chronologically.
fn chronological_items(entries: Vec<HistoryItem>) -> Vec<ThreadItem> {
    entries
        .into_iter()
        .rev()
        .filter_map(|entry| {
            let mut item = events::item_summary(entry.summary?)?;
            item.started_at_ms = item.started_at_ms.or(entry.started_at_ms);
            item.completed_at_ms = item.completed_at_ms.or(entry.completed_at_ms);
            Some(item)
        })
        .collect()
}

async fn check_login(handle: &CloudRequestHandle) -> Result<()> {
    ensure!(
        handle.preview_login_is_current().await,
        super::CloudRecoverySignInChanged
    );
    Ok(())
}

pub(crate) async fn read_file(
    client: &Client,
    handle: &CloudRequestHandle,
    root: &RegisteredPath,
    path: &PathUri,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    // Links inside a preview are relative to that document and must stay in its root.
    path.check_file_link_target()?;
    ensure!(
        root.path.parent().is_some() && path != &root.path && path.starts_with(&root.path),
        "File is outside this Cloud workspace."
    );
    check_login(handle).await?;
    let result = client
        .read_environment_file(
            root.environment_id.as_str(),
            root.path.to_url().as_str(),
            path.to_url().as_str(),
            max_bytes,
        )
        .await;
    check_login(handle).await?;
    result.map_err(Into::into)
}

pub(crate) async fn read_reference_turns(
    client: &Client,
    handle: &CloudRequestHandle,
    thread_id: &str,
    cursor: Option<String>,
    turn_limit: u32,
    items_per_turn: u32,
) -> Result<TurnsPage> {
    check_login(handle).await?;
    let page = client
        .list_turns(&ListTurnsRequest {
            thread_id: thread_id.to_owned(),
            page: HistoryQuery {
                cursor,
                limit: Some(turn_limit),
                order: HistoryOrder::Descending,
                ..Default::default()
            },
        })
        .await?;
    check_login(handle).await?;
    let data = futures::future::try_join_all(page.data.into_iter().map(|entry| async move {
        let mut turn = events::turn(entry.summary)?;
        let items = client
            .list_items(&ListItemsRequest {
                thread_id: thread_id.to_owned(),
                turn_id: Some(turn.id.clone()),
                page: HistoryQuery {
                    limit: Some(items_per_turn),
                    order: HistoryOrder::Descending,
                    ..Default::default()
                },
            })
            .await?;
        turn.items = chronological_items(items.data);
        turn.items_view = TurnItemsView::Summary;
        Ok::<_, color_eyre::Report>(turn)
    }))
    .await?;
    check_login(handle).await?;
    Ok(TurnsPage {
        data,
        next_cursor: page.next_cursor,
        backwards_cursor: page.backwards_cursor,
    })
}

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
        check_login(handle).await?;
        let page = client.list_items(&request).await?;
        let items = chronological_items(page.data);
        if !items.is_empty() || page.next_cursor.is_none() {
            check_login(handle).await?;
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
