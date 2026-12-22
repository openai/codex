use codex_protocol::ThreadId;
use codex_protocol::protocol::ThreadHistoryMode;
use serde::Deserialize;
use serde::Serialize;
use sqlx::Row;

use super::super::LocalThreadStore;
use super::super::rollout_lineage::LineageWalk;
use super::ImageHydration;
use super::TurnReadOptions;
use super::images::hydrate_projected_payloads;
use super::segment_paging::page_item_rows;
use super::segment_paging::page_turn_rows;
use super::segment_paging::read_history_head_from_segments;
use super::segment_paging::validate_page_size;
use super::sqlite_integer;
use super::turn_lookup::find_turn;
use crate::ItemPage;
use crate::ListItemsParams;
use crate::ListTurnsParams;
use crate::StoredThreadItem;
use crate::StoredTurn;
use crate::StoredTurnError;
use crate::StoredTurnItemsView;
use crate::StoredTurnStatus;
use crate::ThreadHistoryHead;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::TurnPage;

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum CursorScope {
    Turns,
    ItemsByCreatedAtOrdinal,
    ItemsByUpdatedAtOrdinal,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HistoryCursor {
    pub requested_thread_id: ThreadId,
    pub rollout_ordinal: u64,
    pub include_anchor: bool,
    pub scope: CursorScope,
}

#[derive(Clone, Copy)]
pub(super) struct RolloutHistoryPosition {
    pub rollout_ordinal: i64,
}

pub(super) struct StoredTurnRow {
    pub metadata_source: Option<(ThreadId, i64)>,
    pub position: RolloutHistoryPosition,
    pub turn_id: String,
    pub client_turn_id: Option<String>,
    pub root_turn_id: Option<String>,
    pub status: StoredTurnStatus,
    pub error: Option<StoredTurnError>,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
    pub first_user_item_id: Option<String>,
    pub final_agent_item_id: Option<String>,
    pub summary_items: Vec<StoredThreadItem>,
}

#[derive(sqlx_macros::FromRow)]
pub(super) struct StoredSummaryColumns {
    summary_first_user_turn_id: Option<String>,
    summary_first_user_item_id: Option<String>,
    summary_first_user_rollout_ordinal: Option<i64>,
    summary_first_user_updated_at_ordinal: Option<i64>,
    summary_first_user_created_at_ms: Option<i64>,
    summary_first_user_started_at_ms: Option<i64>,
    summary_first_user_completed_at_ms: Option<i64>,
    summary_first_user_item_json: Option<String>,
    summary_final_agent_turn_id: Option<String>,
    summary_final_agent_item_id: Option<String>,
    summary_final_agent_rollout_ordinal: Option<i64>,
    summary_final_agent_updated_at_ordinal: Option<i64>,
    summary_final_agent_created_at_ms: Option<i64>,
    summary_final_agent_started_at_ms: Option<i64>,
    summary_final_agent_completed_at_ms: Option<i64>,
    summary_final_agent_item_json: Option<String>,
}

struct StoredSummaryItemColumns {
    turn_id: Option<String>,
    item_id: Option<String>,
    rollout_ordinal: Option<i64>,
    updated_at_ordinal: Option<i64>,
    created_at_ms: Option<i64>,
    started_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
    item_json: Option<String>,
}

pub(super) struct StoredThreadItemRow {
    pub position: RolloutHistoryPosition,
    pub item: StoredThreadItem,
}

pub(in crate::local) async fn read_history_head(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<ThreadHistoryHead> {
    prepare_paginated_read(
        store,
        thread_id,
        /*include_archived*/ true,
        "read_history_head",
        /*project_unindexed*/ true,
    )
    .await?;
    let pool = store.thread_history_db().await?;
    let mut lineage = LineageWalk::for_history_page(store, thread_id).with_missing_history_replay();
    read_history_head_from_segments(pool, &mut lineage, thread_id).await
}

pub(in crate::local) async fn list_turns(
    store: &LocalThreadStore,
    params: ListTurnsParams,
    options: TurnReadOptions<'_>,
) -> ThreadStoreResult<TurnPage> {
    prepare_paginated_read(
        store,
        params.thread_id,
        params.include_archived,
        "list_turns",
        /*project_unindexed*/ true,
    )
    .await?;
    validate_page_size(params.page_size)?;
    let pool = store.thread_history_db().await?;
    let mut lineage =
        LineageWalk::for_history_page(store, params.thread_id).with_missing_history_replay();
    let page_options = TurnReadOptions {
        include_sources: options.include_sources && store.turn_metadata_enabled().await,
        ..options
    };
    let (page, items_revision) = page_turn_rows(pool, &mut lineage, &params, page_options).await?;
    if let Some(turn_id) = options.turn_id
        && page.rows.is_empty()
    {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("turn not found: {turn_id}"),
        });
    }
    let mut turns = Vec::with_capacity(page.rows.len());
    for turn in page.rows {
        let (ordinal, items) = match params.items_view {
            StoredTurnItemsView::NotLoaded => (None, Vec::new()),
            StoredTurnItemsView::Summary
                if matches!(turn.status, StoredTurnStatus::Interrupted)
                    && turn.first_user_item_id.is_none()
                    && turn.final_agent_item_id.is_none() =>
            {
                // Synthetic fork-boundary rows are interrupted without local summary IDs.
                // Load their summary from the earliest visible source turn.
                load_inherited_summary_items(pool, &mut lineage, &turn).await?
            }
            StoredTurnItemsView::Summary => (
                u64::try_from(turn.position.rollout_ordinal).ok(),
                turn.summary_items,
            ),
        };
        let cursor = if options.include_sources
            && options.turn_id.is_none()
            && params.items_view == StoredTurnItemsView::NotLoaded
        {
            Some(serialize_cursor(
                params.thread_id,
                CursorScope::Turns,
                turn.position.rollout_ordinal,
                /*include_anchor*/ true,
            )?)
        } else {
            None
        };
        turns.push((
            ordinal,
            StoredTurn {
                metadata_source: turn.metadata_source,
                cursor,
                turn_id: turn.turn_id,
                client_turn_id: turn.client_turn_id,
                root_turn_id: turn.root_turn_id,
                items,
                items_view: params.items_view,
                status: turn.status,
                error: turn.error,
                started_at: turn.started_at,
                completed_at: turn.completed_at,
                duration_ms: turn.duration_ms,
            },
        ));
    }
    let items = turns
        .iter_mut()
        .flat_map(|(ordinal, turn)| {
            turn.items
                .iter_mut()
                .map(move |item| (*ordinal, &mut item.payload))
        })
        .collect::<Vec<_>>();
    hydrate_projected_payloads(
        store,
        &lineage.into_resolved_lineage(),
        items,
        options.images,
    )
    .await?;

    Ok(TurnPage {
        turns: turns.into_iter().map(|(_, turn)| turn).collect(),
        items_revision,
        next_cursor: page.next_cursor,
        backwards_cursor: page.backwards_cursor,
    })
}

pub(in crate::local) async fn list_items(
    store: &LocalThreadStore,
    mut params: ListItemsParams,
    images: ImageHydration,
) -> ThreadStoreResult<ItemPage> {
    prepare_paginated_read(
        store,
        params.thread_id,
        params.include_archived,
        "list_items",
        /*project_unindexed*/ true,
    )
    .await?;
    if let Some(ids) = &params.item_ids {
        if params.turn_id.is_none()
            || params.position.is_some()
            || params.after_updated_at_ordinal.is_some()
            || params.before_updated_at_ordinal.is_some()
            || params.sort_key != crate::ItemSortKey::CreatedAtOrdinal
            || !(1..=100).contains(&ids.len())
        {
            return Err(ThreadStoreError::InvalidRequest {
                message: "itemIds requires turnId, 1 to 100 IDs, and no cursor or update replay"
                    .to_string(),
            });
        }
        params.page_size = ids.len();
        params.sort_direction = crate::SortDirection::Asc;
    }
    validate_page_size(params.page_size)?;
    let pool = store.thread_history_db().await?;
    let mut lineage =
        LineageWalk::for_history_page(store, params.thread_id).with_missing_history_replay();
    let mut page = page_item_rows(pool, &mut lineage, &params).await?;
    hydrate_projected_payloads(
        store,
        &lineage.into_resolved_lineage(),
        page.rows.iter_mut().map(|row| {
            (
                u64::try_from(row.position.rollout_ordinal).ok(),
                &mut row.item.payload,
            )
        }),
        images,
    )
    .await?;

    Ok(ItemPage {
        items: page.rows.into_iter().map(|row| row.item).collect(),
        next_cursor: page.next_cursor,
        backwards_cursor: page.backwards_cursor,
    })
}

pub(super) async fn validate_thread_for_paginated_reads(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
) -> ThreadStoreResult<()> {
    prepare_paginated_read(
        store,
        thread_id,
        include_archived,
        operation,
        /*project_unindexed*/ false,
    )
    .await
}

async fn prepare_paginated_read(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    operation: &'static str,
    project_unindexed: bool,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db().await else {
        return Err(ThreadStoreError::Unsupported { operation });
    };
    let check_index = || async {
        let Some(metadata) =
            state_db
                .get_thread(thread_id)
                .await
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!("failed to read thread metadata: {err}"),
                })?
        else {
            return Ok(false);
        };
        if metadata.archived_at.is_some() && !include_archived {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!("thread {thread_id} is archived"),
            });
        }
        match metadata.history_mode {
            ThreadHistoryMode::Legacy => Err(ThreadStoreError::Unsupported { operation }),
            ThreadHistoryMode::Paginated => Ok(true),
        }
    };
    if check_index().await? {
        return Ok(());
    }
    if project_unindexed && store.live_recorders.lock().await.contains_key(&thread_id) {
        // The index can appear even if projecting the first append failed. Recheck
        // access under the writer lock, then catch up the live rollout either way.
        let _guard = store.live_writer_locks.lock(thread_id).await;
        let indexed = check_index().await?;
        if let Ok((recorder, rollout_id, ThreadHistoryMode::Paginated)) =
            crate::local::live_writer::live_writer_parts(store, thread_id).await
            && recorder.has_flushed_creation_meta()
        {
            // LineageWalk already projects each history page in rollback mode.
            if store.config.sqlite.prefers_rollback_journal().await {
                return Ok(());
            }
            return crate::local::thread_history_materialization::materialize_to_sqlite(
                store,
                rollout_id,
                recorder.rollout_path(),
            )
            .await;
        }
        if indexed {
            return Ok(());
        }
    }
    Err(ThreadStoreError::Unsupported { operation })
}

async fn load_inherited_summary_items(
    pool: &sqlx::SqlitePool,
    lineage: &mut LineageWalk<'_>,
    turn: &StoredTurnRow,
) -> ThreadStoreResult<(Option<u64>, Vec<StoredThreadItem>)> {
    let lineage = lineage.resolve_all().await?;
    let source = find_turn(pool, lineage.iter().rev(), turn.turn_id.as_str()).await?;
    let Some(segment) = lineage
        .iter()
        .find(|segment| segment.rollout_id() == source.rollout_id)
    else {
        return Ok((None, Vec::new()));
    };
    let start_ordinal = sqlite_integer(segment.start_ordinal(), "rollout ordinal")?;
    let end_ordinal = segment
        .end_ordinal()
        .map(|ordinal| sqlite_integer(ordinal, "rollout ordinal"))
        .transpose()?;
    let rows = sqlx::query(
        r#"
SELECT turn_id, item_id, updated_at_ordinal, created_at_ms, started_at_ms, completed_at_ms, item_json
FROM thread_items
WHERE thread_id = ?
  AND turn_id = ?
  AND rollout_ordinal >= ?
  AND (? IS NULL OR rollout_ordinal < ?)
  AND (item_id = ? OR item_id = ?)
ORDER BY rollout_ordinal ASC
        "#,
    )
    .bind(source.rollout_id.to_string())
    .bind(turn.turn_id.as_str())
    .bind(start_ordinal)
    .bind(end_ordinal)
    .bind(end_ordinal)
    .bind(source.first_user_item_id)
    .bind(source.final_agent_item_id)
    .fetch_all(pool)
    .await
    .map_err(super::thread_history_error)?;
    let items = rows
        .into_iter()
        .map(stored_thread_item)
        .collect::<ThreadStoreResult<_>>()?;
    Ok((u64::try_from(source.rollout_ordinal).ok(), items))
}

pub(super) fn parse_cursor(
    cursor: Option<&str>,
    requested_thread_id: ThreadId,
    scope: CursorScope,
) -> ThreadStoreResult<Option<HistoryCursor>> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let cursor_value: HistoryCursor =
        serde_json::from_str(cursor).map_err(|_| invalid_cursor(cursor))?;
    if cursor_value.requested_thread_id != requested_thread_id || cursor_value.scope != scope {
        return Err(invalid_cursor(cursor));
    }
    Ok(Some(cursor_value))
}

pub(super) fn serialize_cursor(
    requested_thread_id: ThreadId,
    scope: CursorScope,
    rollout_ordinal: i64,
    include_anchor: bool,
) -> ThreadStoreResult<String> {
    let rollout_ordinal =
        u64::try_from(rollout_ordinal).map_err(|_| invalid_cursor("negative rollout ordinal"))?;
    serde_json::to_string(&HistoryCursor {
        requested_thread_id,
        rollout_ordinal,
        include_anchor,
        scope,
    })
    .map_err(super::thread_history_error)
}

pub(super) fn stored_turn_row(
    rollout: ThreadId,
    row: sqlx::sqlite::SqliteRow,
) -> ThreadStoreResult<StoredTurnRow> {
    let status = match row.try_get::<String, _>("status")?.as_str() {
        "completed" => StoredTurnStatus::Completed,
        "interrupted" => StoredTurnStatus::Interrupted,
        "failed" => StoredTurnStatus::Failed,
        "inProgress" => StoredTurnStatus::InProgress,
        status => {
            return Err(ThreadStoreError::Internal {
                message: format!("unknown stored turn status: {status}"),
            });
        }
    };
    let error_json = row.try_get::<Option<String>, _>("error_json")?;
    let error = error_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(super::thread_history_error)?;
    Ok(StoredTurnRow {
        metadata_source: row
            .try_get::<Option<i64>, _>("metadata_position")?
            .map(|position| (rollout, position)),
        position: RolloutHistoryPosition {
            rollout_ordinal: row.try_get("rollout_ordinal")?,
        },
        turn_id: row.try_get("turn_id")?,
        client_turn_id: row.try_get("client_turn_id")?,
        root_turn_id: row.try_get("root_turn_id")?,
        status,
        error,
        started_at: row.try_get("started_at")?,
        completed_at: row.try_get("completed_at")?,
        duration_ms: row.try_get("duration_ms")?,
        first_user_item_id: row.try_get("first_user_item_id")?,
        final_agent_item_id: row.try_get("final_agent_item_id")?,
        summary_items: Vec::new(),
    })
}

impl StoredSummaryColumns {
    pub(super) fn into_stored_items(self) -> ThreadStoreResult<Vec<StoredThreadItem>> {
        let mut summary_items = [
            StoredSummaryItemColumns {
                turn_id: self.summary_first_user_turn_id,
                item_id: self.summary_first_user_item_id,
                rollout_ordinal: self.summary_first_user_rollout_ordinal,
                updated_at_ordinal: self.summary_first_user_updated_at_ordinal,
                created_at_ms: self.summary_first_user_created_at_ms,
                started_at_ms: self.summary_first_user_started_at_ms,
                completed_at_ms: self.summary_first_user_completed_at_ms,
                item_json: self.summary_first_user_item_json,
            }
            .into_stored_item()?,
            StoredSummaryItemColumns {
                turn_id: self.summary_final_agent_turn_id,
                item_id: self.summary_final_agent_item_id,
                rollout_ordinal: self.summary_final_agent_rollout_ordinal,
                updated_at_ordinal: self.summary_final_agent_updated_at_ordinal,
                created_at_ms: self.summary_final_agent_created_at_ms,
                started_at_ms: self.summary_final_agent_started_at_ms,
                completed_at_ms: self.summary_final_agent_completed_at_ms,
                item_json: self.summary_final_agent_item_json,
            }
            .into_stored_item()?,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        summary_items.sort_by_key(|(rollout_ordinal, _)| *rollout_ordinal);
        Ok(summary_items.into_iter().map(|(_, item)| item).collect())
    }
}

impl StoredSummaryItemColumns {
    fn into_stored_item(self) -> ThreadStoreResult<Option<(i64, StoredThreadItem)>> {
        let Some(item_id) = self.item_id else {
            return Ok(None);
        };
        let (
            Some(turn_id),
            Some(rollout_ordinal),
            Some(updated_at_ordinal),
            Some(created_at_ms),
            Some(item_json),
        ) = (
            self.turn_id,
            self.rollout_ordinal,
            self.updated_at_ordinal,
            self.created_at_ms,
            self.item_json,
        )
        else {
            return Err(ThreadStoreError::Internal {
                message: "stored summary item is missing joined columns".to_string(),
            });
        };
        Ok(Some((
            rollout_ordinal,
            StoredThreadItem {
                turn_id,
                item_id,
                updated_at_ordinal: stored_updated_at_ordinal(updated_at_ordinal)?,
                created_at_ms,
                started_at_ms: self.started_at_ms,
                completed_at_ms: self.completed_at_ms,
                payload: serde_json::from_str(&item_json).map_err(super::thread_history_error)?,
            },
        )))
    }
}

pub(super) fn stored_thread_item_row(
    row: sqlx::sqlite::SqliteRow,
) -> ThreadStoreResult<StoredThreadItemRow> {
    let rollout_ordinal = row.try_get::<i64, _>("rollout_ordinal")?;
    if rollout_ordinal < 0 {
        return Err(ThreadStoreError::Internal {
            message: format!("invalid stored item rollout ordinal: {rollout_ordinal}"),
        });
    }
    Ok(StoredThreadItemRow {
        position: RolloutHistoryPosition { rollout_ordinal },
        item: stored_thread_item(row)?,
    })
}

fn stored_thread_item(row: sqlx::sqlite::SqliteRow) -> ThreadStoreResult<StoredThreadItem> {
    let updated_at_ordinal = stored_updated_at_ordinal(row.try_get("updated_at_ordinal")?)?;
    Ok(StoredThreadItem {
        turn_id: row.try_get("turn_id")?,
        item_id: row.try_get("item_id")?,
        updated_at_ordinal,
        created_at_ms: row.try_get("created_at_ms")?,
        started_at_ms: row.try_get("started_at_ms")?,
        completed_at_ms: row.try_get("completed_at_ms")?,
        payload: serde_json::from_str(row.try_get::<&str, _>("item_json")?)
            .map_err(super::thread_history_error)?,
    })
}

fn stored_updated_at_ordinal(updated_at_ordinal: i64) -> ThreadStoreResult<u64> {
    u64::try_from(updated_at_ordinal).map_err(|_| ThreadStoreError::Internal {
        message: format!("invalid stored item updated-at ordinal: {updated_at_ordinal}"),
    })
}

pub(super) fn invalid_cursor(cursor: &str) -> ThreadStoreError {
    ThreadStoreError::InvalidRequest {
        message: format!("invalid cursor: {cursor}"),
    }
}
