use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::user_message_preview;
use futures::TryStreamExt;
use sqlx::Row;

use super::super::LocalThreadStore;
use super::super::rollout_lineage::RolloutLineage;
use super::super::rollout_lineage::RolloutLineageSegment;
use super::sqlite_integer;
use super::thread_history_error;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(in crate::local) struct TurnRow {
    pub rollout_id: ThreadId,
    pub rollout_ordinal: i64,
    pub rollout_byte_offset: Option<i64>,
    pub rollout_end_ordinal: Option<i64>,
    pub rollout_end_byte_offset: Option<i64>,
    pub status: String,
    pub first_user_item_id: Option<String>,
    pub final_agent_item_id: Option<String>,
}

pub(in crate::local) async fn first_message_preview(
    store: &LocalThreadStore,
    prefix: &RolloutLineage,
) -> ThreadStoreResult<Option<String>> {
    let pool = store.thread_history_db().await?;
    for segment in prefix.for_history_page().await?.segments() {
        // Keep the legacy fallback in sync with delivered_prompt_preview so Rust
        // only loads tool outputs that can supply a preview.
        let mut messages = sqlx::query_scalar::<_, String>(
            r#"SELECT item_json FROM thread_items
               WHERE thread_id = ?1 AND rollout_ordinal >= ?2 AND rollout_ordinal < ?3
                 AND updated_at_ordinal < ?3
                 AND CASE COALESCE(NULLIF(item_type, ''), json_extract(item_json, '$.type'))
                     WHEN 'userMessage' THEN 1
                     WHEN 'functionCallOutput' THEN COALESCE(
                         json_extract(item_json, '$.kind') IN ('delegation', 'automation'),
                         (json_extract(item_json, '$.namespace') IN ('codex_app', 'codex_tui')
                          AND json_extract(item_json, '$.name') IN ('create_thread', 'send_message_to_thread'))
                         OR (json_extract(item_json, '$.namespace') = 'agent'
                             AND json_extract(item_json, '$.name') = 'automation_run')
                         OR (json_extract(item_json, '$.namespace') = 'codex_app'
                             AND json_extract(item_json, '$.name') = 'automation_update')
                     )
                     ELSE 0
                 END
               ORDER BY rollout_ordinal"#,
        )
        .bind(segment.rollout_id().to_string())
        .bind(sqlite_integer(segment.start_ordinal(), "rollout ordinal")?)
        .bind(
            segment
                .end_ordinal()
                .map(|end| sqlite_integer(end, "rollout ordinal"))
                .transpose()?,
        )
        .fetch(pool);
        while let Some(json) = messages.try_next().await.map_err(thread_history_error)? {
            let preview = match serde_json::from_str(&json).map_err(thread_history_error)? {
                ThreadItemPayload::UserMessage {
                    id,
                    client_id,
                    content,
                } => {
                    let user = UserMessageItem {
                        id,
                        client_id,
                        content: content.into_iter().map(UserInput::into_core).collect(),
                    };
                    user_message_preview(&user.as_legacy_user_message_event())
                }
                ThreadItemPayload::FunctionCallOutput {
                    id,
                    name,
                    namespace,
                    kind,
                    is_steer,
                    output,
                } => codex_state::delivered_prompt_preview(&FunctionCallOutputItem {
                    id,
                    name,
                    namespace,
                    kind,
                    is_steer,
                    output,
                }),
                _ => None,
            };
            if preview.is_some() {
                return Ok(preview);
            }
        }
    }
    Ok(None)
}

pub(in crate::local) async fn find_source_turn(
    pool: &sqlx::SqlitePool,
    lineage: &RolloutLineage,
    turn_id: &str,
) -> ThreadStoreResult<TurnRow> {
    find_turn(pool, lineage.segments().iter(), turn_id).await
}

pub(in crate::local) async fn find_visible_turn(
    pool: &sqlx::SqlitePool,
    lineage: &RolloutLineage,
    turn_id: &str,
) -> ThreadStoreResult<TurnRow> {
    find_turn(pool, lineage.segments().iter().rev(), turn_id).await
}

pub(super) async fn find_turn<'a>(
    pool: &sqlx::SqlitePool,
    segments: impl Iterator<Item = &'a RolloutLineageSegment>,
    turn_id: &str,
) -> ThreadStoreResult<TurnRow> {
    for segment in segments {
        if let Some(row) = query_turn_row(pool, segment, turn_id).await? {
            return Ok(row);
        }
    }
    Err(ThreadStoreError::InvalidRequest {
        message: format!("turn not found: {turn_id}"),
    })
}

async fn query_turn_row(
    pool: &sqlx::SqlitePool,
    segment: &RolloutLineageSegment,
    turn_id: &str,
) -> ThreadStoreResult<Option<TurnRow>> {
    let end_ordinal = segment
        .end_ordinal()
        .map(|ordinal| sqlite_integer(ordinal, "rollout ordinal"))
        .transpose()?;
    sqlx::query(
        r#"
SELECT
    rollout_ordinal,
    rollout_byte_offset,
    rollout_end_ordinal,
    rollout_end_byte_offset,
    status,
    first_user_item_id,
    final_agent_item_id
FROM thread_turns
WHERE thread_id = ?
  AND turn_id = ?
  AND rollout_ordinal >= ?
  AND (? IS NULL OR rollout_ordinal < ?)
        "#,
    )
    .bind(segment.rollout_id().to_string())
    .bind(turn_id)
    .bind(sqlite_integer(segment.start_ordinal(), "rollout ordinal")?)
    .bind(end_ordinal)
    .bind(end_ordinal)
    .fetch_optional(pool)
    .await
    .map_err(|err| ThreadStoreError::Internal {
        message: format!("failed to resolve logical turn: {err}"),
    })
    .map(|row| {
        row.map(|row| TurnRow {
            rollout_id: segment.rollout_id(),
            rollout_ordinal: row.get("rollout_ordinal"),
            rollout_byte_offset: row.get("rollout_byte_offset"),
            rollout_end_ordinal: row.get("rollout_end_ordinal"),
            rollout_end_byte_offset: row.get("rollout_end_byte_offset"),
            status: row.get("status"),
            first_user_item_id: row.get("first_user_item_id"),
            final_agent_item_id: row.get("final_agent_item_id"),
        })
    })
}
