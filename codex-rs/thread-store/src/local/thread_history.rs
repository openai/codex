use std::path::Path;
use std::sync::atomic::Ordering;

use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use codex_protocol::models::MessagePhase;
use codex_protocol::realtime::RealtimeItem;
use codex_state::SqlitePoolWriteExt;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

mod images;
mod page_segments;
mod read;
mod realtime;
mod realtime_stream;
mod search;
mod segment_paging;
mod turn_lookup;
pub(super) mod turn_sources;

pub use images::ImageHydration;
pub(super) use read::list_items;
pub(super) use read::list_turns;
pub(super) use read::read_history_head;
pub(super) use realtime::list_timeline;
pub(super) use realtime_stream::has_canonical_realtime_session;
pub(super) use realtime_stream::list_realtime;
pub(super) use realtime_stream::load_realtime_session;
pub(super) use realtime_stream::load_realtime_session_head;
pub(super) use search::search_thread_occurrences;
pub(super) use turn_lookup::find_source_turn;
pub(super) use turn_lookup::find_visible_turn;
pub(super) use turn_lookup::first_message_preview;

#[derive(Clone, Copy, Default)]
pub(super) struct TurnReadOptions<'a> {
    pub include_sources: bool,
    pub images: ImageHydration,
    pub turn_id: Option<&'a str>,
}

/// A valid complete rollout line with its absolute byte span in durable JSONL.
///
/// `start_byte_offset..end_byte_offset` includes the terminating newline.
pub(super) struct ProjectedRolloutLine {
    pub ordinal: u64,
    pub start_byte_offset: u64,
    pub end_byte_offset: u64,
    pub verifiable: bool,
    pub fallback_created_at_ms: Option<i64>,
    pub changes: ThreadHistoryChangeSet,
    pub realtime_item: Option<RealtimeItem>,
}

/// One ordered update to apply while advancing a rollout projection checkpoint.
///
/// Skipped ordinal ranges keep the byte and ordinal checkpoints describing the same durable
/// prefix even when a complete rollout line cannot be projected.
pub(super) enum RolloutProjectionStep {
    Line(Box<ProjectedRolloutLine>),
    SkippedOrdinalRange {
        start_ordinal: u64,
        end_ordinal_exclusive: u64,
    },
}

pub(super) struct RolloutProjectionState {
    pub next_byte_offset: u64,
    pub next_ordinal: u64,
}

pub(super) async fn projection_state(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<Option<RolloutProjectionState>> {
    if store.state_db.is_none() {
        return Ok(None);
    }
    let db_path = store.config.sqlite.thread_history_db_path();
    if !tokio::fs::try_exists(db_path.as_path())
        .await
        .map_err(thread_history_error)?
    {
        return Ok(None);
    }

    let pool = store.thread_history_db().await?;
    let state = sqlx::query_as::<_, (i64, i64)>(
        r#"
SELECT next_rollout_byte_offset, next_rollout_ordinal
FROM thread_history_projection_state
WHERE thread_id = ?
        "#,
    )
    .bind(thread_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(thread_history_error)?;
    state
        .map(|(next_byte_offset, next_ordinal)| {
            Ok(RolloutProjectionState {
                next_byte_offset: u64::try_from(next_byte_offset).map_err(|_| {
                    ThreadStoreError::Internal {
                        message: format!(
                            "thread history projection for {thread_id} has a negative byte offset"
                        ),
                    }
                })?,
                next_ordinal: u64::try_from(next_ordinal).map_err(|_| {
                    ThreadStoreError::Internal {
                        message: format!(
                            "thread history projection for {thread_id} has a negative ordinal"
                        ),
                    }
                })?,
            })
        })
        .transpose()
}

pub(super) async fn apply_projection(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: Option<&Path>,
    start_offset: u64,
    next_offset: u64,
    initial_ordinal: u64,
    projections: Vec<RolloutProjectionStep>,
) -> ThreadStoreResult<()> {
    let pool = store.thread_history_db().await?;
    // Write the projected rows and advance the JSONL offset and ordinal in one transaction. If
    // SQLite fails, it stays behind the durable rollout instead of claiming data it did not
    // materialize.
    let _writer = store
        .thread_history_writer
        .acquire()
        .await
        .map_err(thread_history_error)?;
    let subscriber =
        if let Some(sender) = store.turn_changes.get().filter(|_| rollout_path.is_some()) {
            let coordination = store.live_writer_locks.coordination(thread_id).await;
            (!coordination
                .turn_change_notifications_stopped
                .load(Ordering::Relaxed))
            .then_some((sender, coordination))
        } else {
            None
        };
    let mut transaction = pool.begin_immediate().await.map_err(thread_history_error)?;
    let thread_id_string = thread_id.to_string();
    let projection_state = sqlx::query_as::<_, (i64, i64)>(
        r#"
SELECT next_rollout_byte_offset, next_rollout_ordinal
FROM thread_history_projection_state
WHERE thread_id = ?
        "#,
    )
    .bind(thread_id_string.as_str())
    .fetch_optional(&mut *transaction)
    .await
    .map_err(thread_history_error)?;
    // Deletion removes the rollout before clearing this checkpoint. Once the checkpoint
    // is gone, a batch already read from the deleted file must not recreate history.
    if projection_state.is_none()
        && let Some(rollout_path) = rollout_path
        && codex_rollout::existing_rollout_path(rollout_path)
            .await
            .is_none()
    {
        return Err(ThreadStoreError::ThreadNotFound { thread_id });
    }
    let rollout = thread_id;
    let mut changed = Vec::new();
    let thread_id = thread_id_string;
    let (expected_offset, committed_ordinal) =
        projection_state.unwrap_or((0, sqlite_integer(initial_ordinal, "rollout ordinal")?));
    let mut verified = subscriber.is_some();
    let mut verified_end = expected_offset;
    let start_offset = sqlite_integer(start_offset, "rollout byte offset")?;
    let next_offset = sqlite_integer(next_offset, "rollout byte offset")?;
    if expected_offset < start_offset {
        return Err(ThreadStoreError::Internal {
            message: format!("thread history projection for {thread_id} is behind durable rollout"),
        });
    }

    let replaying = expected_offset > start_offset;
    if replaying && expected_offset >= next_offset {
        return transaction.rollback().await.map_err(thread_history_error);
    }

    let mut items_changed = false;
    let mut next_ordinal = committed_ordinal;
    for projection in projections {
        match projection {
            RolloutProjectionStep::Line(projection) => {
                let line_end = sqlite_integer(projection.end_byte_offset, "rollout byte offset")?;
                if replaying && line_end <= expected_offset {
                    continue;
                }
                let ordinal = sqlite_integer(projection.ordinal, "rollout ordinal")?;
                if ordinal != next_ordinal {
                    return Err(ThreadStoreError::Internal {
                        message: format!(
                            "thread history projection for {thread_id} expected ordinal {next_ordinal}, got {ordinal}"
                        ),
                    });
                }
                let line_start =
                    sqlite_integer(projection.start_byte_offset, "rollout byte offset")?;
                verified &= projection.verifiable && verified_end == line_start;
                verified_end = line_end;
                items_changed |= !projection.changes.changed_items.is_empty();
                apply_change_set(
                    &mut transaction,
                    thread_id.as_str(),
                    ordinal,
                    line_start,
                    line_end,
                    projection.fallback_created_at_ms,
                    &projection.changes,
                )
                .await?;
                if verified && !projection.changes.is_empty() {
                    changed.push((ordinal, projection.changes));
                }
                if let Some(item) = projection.realtime_item {
                    let item_json = serde_json::to_string(&item).map_err(thread_history_error)?;
                    sqlx::query(
                        r#"
INSERT INTO thread_realtime_items (
    thread_id,
    item_id,
    rollout_ordinal,
    created_at_ms,
    item_type,
    item_json
) VALUES (?, ?, ?, ?, json_extract(?, '$.type'), ?)
ON CONFLICT(thread_id, item_id) DO NOTHING
                        "#,
                    )
                    .bind(thread_id.as_str())
                    .bind(item.id.as_str())
                    .bind(ordinal)
                    .bind(projection.fallback_created_at_ms.ok_or_else(|| {
                        ThreadStoreError::Internal {
                            message: "realtime rollout item is missing its timestamp".to_string(),
                        }
                    })?)
                    .bind(item_json.as_str())
                    .bind(item_json.as_str())
                    .execute(&mut *transaction)
                    .await
                    .map_err(thread_history_error)?;
                }
                next_ordinal =
                    next_ordinal
                        .checked_add(1)
                        .ok_or_else(|| ThreadStoreError::Internal {
                            message: "rollout ordinal exceeds SQLite integer range".to_string(),
                        })?;
            }
            RolloutProjectionStep::SkippedOrdinalRange {
                start_ordinal,
                end_ordinal_exclusive,
            } => {
                let start_ordinal = sqlite_integer(start_ordinal, "rollout ordinal")?;
                let end_ordinal_exclusive =
                    sqlite_integer(end_ordinal_exclusive, "rollout ordinal")?;
                // skip ranges that the checkpoint already covers
                if replaying && end_ordinal_exclusive <= committed_ordinal {
                    continue;
                }
                if start_ordinal != next_ordinal {
                    return Err(ThreadStoreError::Internal {
                        message: format!(
                            "thread history projection for {thread_id} expected ordinal {next_ordinal}, got {start_ordinal}"
                        ),
                    });
                }
                if end_ordinal_exclusive <= start_ordinal {
                    return Err(ThreadStoreError::Internal {
                        message: format!(
                            "thread history projection for {thread_id} has an empty skipped ordinal range"
                        ),
                    });
                }
                verified = false;
                next_ordinal = end_ordinal_exclusive;
            }
        }
    }

    sqlx::query(
        r#"
INSERT INTO thread_history_projection_state (
    thread_id,
    next_rollout_byte_offset,
    next_rollout_ordinal,
    items_revision,
    items_revision_byte_offset
) VALUES (?1, ?2, ?3, hex(randomblob(16)), ?2)
ON CONFLICT(thread_id) DO UPDATE SET
    items_revision = CASE
        WHEN ?4 OR items_revision_byte_offset IS NOT next_rollout_byte_offset
        THEN excluded.items_revision
        ELSE items_revision
    END,
    items_revision_byte_offset = excluded.next_rollout_byte_offset,
    next_rollout_byte_offset = excluded.next_rollout_byte_offset,
    next_rollout_ordinal = excluded.next_rollout_ordinal
        "#,
    )
    .bind(thread_id.as_str())
    .bind(next_offset)
    .bind(next_ordinal)
    .bind(items_changed)
    .execute(&mut *transaction)
    .await
    .map_err(thread_history_error)?;
    transaction.commit().await.map_err(thread_history_error)?;
    if let Some((sender, coordination)) = subscriber {
        if !verified || verified_end != next_offset {
            coordination
                .turn_change_notifications_stopped
                .store(true, Ordering::Relaxed);
        } else {
            sender(crate::TurnChange::Updated {
                rollout,
                range: expected_offset..next_offset,
                changes: changed,
            });
        }
    }
    Ok(())
}

pub(super) async fn history_db_for_delete(
    store: &LocalThreadStore,
) -> ThreadStoreResult<Option<&sqlx::SqlitePool>> {
    let db_path = store.config.sqlite.thread_history_db_path();
    if !tokio::fs::try_exists(db_path.as_path())
        .await
        .map_err(thread_history_delete_error)?
    {
        return Ok(None);
    }
    store.thread_history_db().await.map(Some)
}

pub(super) async fn delete_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    let Some(pool) = history_db_for_delete(store).await? else {
        return Ok(());
    };
    let _writer = store
        .thread_history_writer
        .acquire()
        .await
        .map_err(thread_history_delete_error)?;
    let mut transaction = pool
        .begin_immediate()
        .await
        .map_err(thread_history_delete_error)?;
    let rollout = thread_id;
    let thread_id = thread_id.to_string();
    sqlx::query("DELETE FROM thread_items WHERE thread_id = ?")
        .bind(thread_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(thread_history_delete_error)?;
    sqlx::query("DELETE FROM thread_realtime_items WHERE thread_id = ?")
        .bind(thread_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(thread_history_delete_error)?;
    sqlx::query("DELETE FROM thread_turns WHERE thread_id = ?")
        .bind(thread_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(thread_history_delete_error)?;
    sqlx::query("DELETE FROM thread_history_projection_state WHERE thread_id = ?")
        .bind(thread_id.as_str())
        .execute(&mut *transaction)
        .await
        .map_err(thread_history_delete_error)?;
    transaction
        .commit()
        .await
        .map_err(thread_history_delete_error)?;
    if let Some(sender) = store.turn_changes.get() {
        sender(crate::TurnChange::Deleted(rollout));
    }
    Ok(())
}

async fn apply_change_set(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    thread_id: &str,
    rollout_ordinal: i64,
    rollout_byte_offset: i64,
    rollout_end_byte_offset: i64,
    fallback_created_at_ms: Option<i64>,
    changes: &ThreadHistoryChangeSet,
) -> ThreadStoreResult<()> {
    for turn in &changes.changed_turns {
        let turn_id = &turn.turn_id;
        let error_json = turn
            .error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(thread_history_error)?;
        let (terminal_ordinal, terminal_byte_offset) = match &turn.status {
            TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed => {
                (Some(rollout_ordinal), Some(rollout_end_byte_offset))
            }
            TurnStatus::InProgress => (None, None),
        };
        // The same turn can appear again as it moves from started to completed. Update its latest
        // status, error, and timestamps, but keep the rollout ordinal from the first record that
        // created it.
        sqlx::query(
            r#"
INSERT INTO thread_turns (
    thread_id,
    turn_id,
    client_turn_id,
    root_turn_id,
    rollout_ordinal,
    rollout_byte_offset,
    rollout_end_ordinal,
    rollout_end_byte_offset,
    status,
    error_json,
    started_at,
    completed_at,
    duration_ms
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT(thread_id, turn_id) DO UPDATE SET
    root_turn_id = COALESCE(thread_turns.root_turn_id, excluded.root_turn_id),
    rollout_end_ordinal = excluded.rollout_end_ordinal,
    rollout_end_byte_offset = excluded.rollout_end_byte_offset,
    status = excluded.status,
    error_json = excluded.error_json,
    started_at = excluded.started_at,
    completed_at = excluded.completed_at,
    duration_ms = excluded.duration_ms
WHERE thread_turns.rollout_end_ordinal IS NULL
  AND thread_turns.status = 'inProgress'
            "#,
        )
        .bind(thread_id)
        .bind(turn_id.as_str())
        .bind(turn.client_turn_id.as_deref())
        .bind(turn.root_turn_id.as_deref())
        .bind(rollout_ordinal)
        .bind(rollout_byte_offset)
        .bind(terminal_ordinal)
        .bind(terminal_byte_offset)
        .bind(turn_status(&turn.status))
        .bind(error_json)
        .bind(turn.started_at)
        .bind(turn.completed_at)
        .bind(turn.duration_ms)
        .execute(&mut **transaction)
        .await
        .map_err(thread_history_error)?;

        // Review turns can persist completed items before their turn lifecycle record. Fill the
        // summary IDs from those older item rows when the turn row finally arrives.
        sqlx::query(
            r#"
UPDATE thread_turns
SET
    first_user_item_id = COALESCE(
        first_user_item_id,
        (
            SELECT item_id
            FROM thread_items
            WHERE thread_id = ?
              AND turn_id = ?
              AND (
                item_type = 'userMessage'
                OR (item_type = '' AND json_extract(item_json, '$.type') = 'userMessage')
              )
            ORDER BY rollout_ordinal
            LIMIT 1
        )
    ),
    final_agent_item_id = COALESCE(
        (
            SELECT item_id
            FROM thread_items
            WHERE thread_id = ?
              AND turn_id = ?
              AND (
                item_type = 'agentMessage'
                OR (item_type = '' AND json_extract(item_json, '$.type') = 'agentMessage')
              )
              AND json_extract(item_json, '$.phase') = 'final_answer'
            ORDER BY rollout_ordinal DESC
            LIMIT 1
        ),
        CASE
            WHEN status IN ('completed', 'interrupted', 'failed') THEN (
                SELECT item_id
                FROM thread_items
                WHERE thread_id = ?
                  AND turn_id = ?
                  AND (
                    item_type = 'agentMessage'
                    OR (item_type = '' AND json_extract(item_json, '$.type') = 'agentMessage')
                  )
                  AND json_extract(item_json, '$.phase') IS NULL
                ORDER BY rollout_ordinal DESC
                LIMIT 1
            )
        END,
        final_agent_item_id
    )
WHERE thread_id = ?
  AND turn_id = ?
  AND (
    rollout_end_ordinal = ?
    OR status = 'inProgress'
  )
            "#,
        )
        .bind(thread_id)
        .bind(turn_id.as_str())
        .bind(thread_id)
        .bind(turn_id.as_str())
        .bind(thread_id)
        .bind(turn_id.as_str())
        .bind(thread_id)
        .bind(turn_id.as_str())
        .bind(rollout_ordinal)
        .execute(&mut **transaction)
        .await
        .map_err(thread_history_error)?;
    }

    for change in &changes.changed_items {
        let item = &change.item;
        let created_at_ms =
            item.started_at_ms
                .or(fallback_created_at_ms)
                .ok_or_else(|| ThreadStoreError::Internal {
                    message: format!(
                        "thread history projection for {thread_id} is missing an item creation timestamp"
                    ),
                })?;
        let item_id = item.id().to_string();
        let item_json = serde_json::to_string(&item.payload).map_err(thread_history_error)?;
        // Completed items are immutable: local producers emit ItemCompleted exactly once per
        // item. Tolerate an unexpected duplicate defensively so it cannot poison materialization,
        // preserving the original creation ordinal and timestamp while updating its snapshot.
        sqlx::query(
            r#"
INSERT INTO thread_items (
    thread_id,
    turn_id,
    item_id,
    rollout_ordinal,
    updated_at_ordinal,
    created_at_ms,
    started_at_ms,
    completed_at_ms,
    item_type,
    item_json
) VALUES (?, ?, ?, ?, ?, ?, ?, ?, json_extract(?, '$.type'), ?)
ON CONFLICT(thread_id, turn_id, item_id) DO UPDATE SET
    updated_at_ordinal = excluded.updated_at_ordinal,
    started_at_ms = COALESCE(thread_items.started_at_ms, excluded.started_at_ms),
    completed_at_ms = COALESCE(thread_items.completed_at_ms, excluded.completed_at_ms),
    item_type = excluded.item_type,
    item_json = excluded.item_json
            "#,
        )
        .bind(thread_id)
        .bind(change.turn_id.as_str())
        .bind(item_id.as_str())
        .bind(rollout_ordinal)
        .bind(rollout_ordinal)
        .bind(created_at_ms)
        .bind(item.started_at_ms)
        .bind(item.completed_at_ms)
        .bind(item_json.as_str())
        .bind(item_json)
        .execute(&mut **transaction)
        .await
        .map_err(thread_history_error)?;

        // The historical first_user_item_id column points at the opening prompt.
        // Only pre-turn compaction can precede a delivered prompt.
        match &item.payload {
            ThreadItemPayload::UserMessage { .. }
            | ThreadItemPayload::FunctionCallOutput { .. } => {
                let user = matches!(item.payload, ThreadItemPayload::UserMessage { .. });
                if !user && !TurnItemsView::is_delivered_prompt(&item.payload) {
                    continue;
                }
                sqlx::query(
                    r#"
UPDATE thread_turns
SET first_user_item_id = ?1
WHERE thread_id = ?2
  AND turn_id = ?3
  AND first_user_item_id IS NULL
  AND rollout_end_ordinal IS NULL
  AND status = 'inProgress'
  AND (?4 OR NOT EXISTS (
    SELECT 1 FROM thread_items
    WHERE thread_id = ?2 AND turn_id = ?3 AND rollout_ordinal < ?5
      AND item_type <> 'contextCompaction'
  ))
                    "#,
                )
                .bind(item_id.as_str())
                .bind(thread_id)
                .bind(change.turn_id.as_str())
                .bind(user)
                .bind(rollout_ordinal)
                .execute(&mut **transaction)
                .await
                .map_err(thread_history_error)?;
            }
            ThreadItemPayload::AgentMessage {
                phase: Some(MessagePhase::FinalAnswer),
                ..
            } => {
                sqlx::query(
                    r#"
UPDATE thread_turns
SET final_agent_item_id = ?
WHERE thread_id = ?
  AND turn_id = ?
  AND rollout_end_ordinal IS NULL
  AND status = 'inProgress'
                    "#,
                )
                .bind(item_id.as_str())
                .bind(thread_id)
                .bind(change.turn_id.as_str())
                .execute(&mut **transaction)
                .await
                .map_err(thread_history_error)?;
            }
            ThreadItemPayload::AgentMessage {
                phase: Some(MessagePhase::Commentary | MessagePhase::PartialAnswer) | None,
                ..
            }
            | ThreadItemPayload::HookPrompt { .. }
            | ThreadItemPayload::Plan { .. }
            | ThreadItemPayload::Reasoning { .. }
            | ThreadItemPayload::CommandExecution { .. }
            | ThreadItemPayload::FileChange { .. }
            | ThreadItemPayload::McpToolCall { .. }
            | ThreadItemPayload::DynamicToolCall { .. }
            | ThreadItemPayload::CollabAgentToolCall { .. }
            | ThreadItemPayload::SubAgentActivity { .. }
            | ThreadItemPayload::WebSearch(_)
            | ThreadItemPayload::ImageView { .. }
            | ThreadItemPayload::Sleep(_)
            | ThreadItemPayload::ImageGeneration(_)
            | ThreadItemPayload::EnteredReviewMode { .. }
            | ThreadItemPayload::ExitedReviewMode { .. }
            | ThreadItemPayload::ContextCompaction { .. } => {}
        }
    }
    Ok(())
}

fn turn_status(status: &TurnStatus) -> &'static str {
    match status {
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Failed => "failed",
        TurnStatus::InProgress => "inProgress",
    }
}

fn sqlite_integer(value: u64, field: &str) -> ThreadStoreResult<i64> {
    i64::try_from(value).map_err(|_| ThreadStoreError::Internal {
        message: format!("{field} exceeds SQLite integer range"),
    })
}

fn thread_history_error(err: impl std::error::Error + Send + Sync + 'static) -> ThreadStoreError {
    let err = err.into();
    let message = format!("failed to access thread history: {err}");
    if codex_state::is_sqlite_corruption_error(&err) {
        ThreadStoreError::HistoryCorrupt { message }
    } else {
        ThreadStoreError::Internal { message }
    }
}

impl From<sqlx::Error> for ThreadStoreError {
    fn from(err: sqlx::Error) -> Self {
        thread_history_error(err)
    }
}

fn thread_history_delete_error(err: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to delete thread history: {err}"),
    }
}
