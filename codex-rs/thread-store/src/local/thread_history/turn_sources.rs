//! Observe ordered, committed projections without rereading item bodies.

use std::ops::Range;

use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_protocol::ThreadId;

use super::LocalThreadStore;
use super::thread_history_error;
use crate::ThreadStoreResult;

pub(crate) type Subscriber = dyn Fn(TurnChange) + Send + Sync;

pub enum TurnChange {
    Updated {
        rollout: ThreadId,
        range: Range<i64>,
        changes: Vec<(i64, ThreadHistoryChangeSet)>,
    },
    Deleted(ThreadId),
    /// Final net counts, delivered before the completion is persisted.
    FileEdits {
        rollout: ThreadId,
        turn_id: String,
        edits: Vec<codex_app_server_protocol::ThreadTurnMetadataFileEdit>,
    },
}

impl LocalThreadStore {
    /// The callback runs under writer ordering after commit and must never block.
    pub fn subscribe_turn_changes(
        &self,
        send: impl Fn(TurnChange) + Send + Sync + 'static,
    ) -> bool {
        self.turn_changes.set(Box::new(send)).is_ok()
    }

    /// Match the original start so a duplicate cannot hide missing history.
    /// The indexed item checks reject pre-start items and replacements (fewer
    /// stored rows than observed completions) without reading item bodies.
    pub async fn completed_turn_metadata(
        &self,
        rollout: ThreadId,
        turn_id: &str,
        start: i64,
        end: i64,
        count: i64,
        prompt_id: Option<&str>,
    ) -> ThreadStoreResult<Option<(i64, Option<i64>)>> {
        sqlx::query_as(
            "SELECT t.rollout_end_ordinal, f.rollout_ordinal
             FROM thread_turns t
             LEFT JOIN thread_items f ON f.thread_id=?1 AND f.turn_id=?2
                AND f.item_id=t.final_agent_item_id AND f.item_type='agentMessage'
             WHERE t.thread_id=?1 AND t.turn_id=?2 AND t.status='completed'
                AND t.rollout_ordinal=?3 AND t.rollout_end_ordinal=?4
                AND t.first_user_item_id IS ?6
                AND NOT EXISTS (SELECT 1 FROM thread_items WHERE thread_id=?1 AND turn_id=?2 AND rollout_ordinal<?3)
                AND (SELECT count(*) FROM thread_items WHERE thread_id=?1 AND turn_id=?2 AND rollout_ordinal<?4)=?5",
        )
        .bind(rollout.to_string())
        .bind(turn_id)
        .bind(start)
        .bind(end)
        .bind(count)
        .bind(prompt_id)
        .fetch_optional(self.thread_history_db().await?)
        .await
        .map_err(thread_history_error)
    }
}
