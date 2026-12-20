//! Pages facts whose completion position still matches history.
use std::time::Duration;

use codex_app_server_protocol::ThreadMetadataEntry;
use codex_app_server_protocol::ThreadMetadataListParams;
use codex_app_server_protocol::ThreadMetadataListResponse;
use codex_app_server_protocol::ThreadTurnMetadataPage;
use codex_protocol::ThreadId;
use codex_thread_store::ListTurnsParams;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::SortDirection;
use codex_thread_store::StoredTurn;
use codex_thread_store::StoredTurnItemsView;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreResult;
use futures::TryStreamExt;
use serde::Deserialize;
use serde::Serialize;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::pool::PoolConnection;

use super::CACHE_FILE;
use super::TurnCache;

const PAGE_RECORDS: u32 = 128;
const READ_WAIT: Duration = Duration::from_millis(50);

/// Original item ordinal and index among that item's facts.
type FactKey = (i64, i64);

#[derive(Serialize, Deserialize)]
enum Cursor {
    /// History validates the thread scope in its own cursor.
    Thread(String, Option<FactKey>, #[serde(default)] Option<ThreadId>),
    Turn(ThreadId, String, FactKey),
}

impl Cursor {
    fn encode(&self) -> ThreadStoreResult<String> {
        serde_json::to_string(self).map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to encode metadata cursor: {err}"),
        })
    }
}

impl TurnCache {
    pub(crate) async fn open_reader(&self, turns: &[StoredTurn]) -> Option<PoolConnection<Sqlite>> {
        turns.iter().find_map(|turn| turn.metadata_source)?;
        let checkout = async {
            let pool = self
                .reader
                .get_or_try_init(|| async {
                    let path = self.sqlite.home().join(CACHE_FILE);
                    self.sqlite
                        .open_read_only_pool(&path, Some(READ_WAIT))
                        .await
                })
                .await?;
            pool.acquire().await
        };
        // Bound time queued behind another reader, including initial pool setup.
        let mut db = tokio::time::timeout(READ_WAIT, checkout).await.ok()?.ok()?;
        super::initialized(&mut db).await.ok()?.then_some(db)
    }

    pub(crate) async fn list(
        &self,
        store: &LocalThreadStore,
        params: ThreadMetadataListParams,
    ) -> ThreadStoreResult<ThreadMetadataListResponse> {
        let thread = ThreadId::from_string(&params.thread_id).map_err(|err| {
            ThreadStoreError::InvalidRequest {
                message: format!("invalid thread id: {err}"),
            }
        })?;
        let limit = params.limit.unwrap_or(PAGE_RECORDS).clamp(1, PAGE_RECORDS) as usize;
        let (anchor, after, source) = match params.cursor.as_deref().map(serde_json::from_str) {
            None => (None, None, None),
            Some(Ok(Cursor::Thread(anchor, key, rollout))) if params.turn_id.is_none() => {
                (Some(anchor), key, Some(rollout.unwrap_or(thread)))
            }
            Some(Ok(Cursor::Turn(id, turn, key)))
                if id == thread && params.turn_id.as_ref() == Some(&turn) =>
            {
                (None, Some(key), None)
            }
            _ => {
                return Err(ThreadStoreError::InvalidRequest {
                    message: "invalid metadata cursor for this listing".into(),
                });
            }
        };
        let page = store
            .list_turns_with_sources(
                ListTurnsParams {
                    thread_id: thread,
                    include_archived: true,
                    cursor: anchor.clone(),
                    page_size: 16,
                    sort_direction: SortDirection::Desc,
                    items_view: StoredTurnItemsView::NotLoaded,
                },
                params.turn_id.as_deref(),
                codex_thread_store::ImageHydration::Eager,
            )
            .await?;
        let mut db = self.open_reader(&page.turns).await;
        let mut response = ThreadMetadataListResponse::default();
        for turn in page.turns {
            // A replacement turn can reuse the discarded turn's ordinal.
            let after = after.filter(|_| {
                anchor == turn.cursor
                    && source.is_none_or(|id| {
                        turn.metadata_source
                            .is_some_and(|(rollout, _)| rollout == id)
                    })
            });
            let remaining = limit - response.data.len();
            if let Some(records) =
                Self::records(db.as_deref_mut(), thread, &turn, after, remaining).await
            {
                response.data.extend(records.data);
                if records.next_cursor.is_some() {
                    response.next_cursor = records.next_cursor;
                    return Ok(response);
                }
            } else {
                response.unavailable_turn_ids.push(turn.turn_id);
            }
        }
        response.next_cursor = page
            .next_cursor
            .map(|next| Cursor::Thread(next, None, None).encode())
            .transpose()?;
        Ok(response)
    }

    pub(crate) async fn records(
        db: Option<&mut SqliteConnection>,
        thread: ThreadId,
        turn: &StoredTurn,
        mut after: Option<FactKey>,
        limit: usize,
    ) -> Option<ThreadTurnMetadataPage> {
        let (rollout, position) = turn.metadata_source?;
        let (ordinal, index) = after.unwrap_or((i64::MIN, -1));
        // An absent turn is unavailable. A matched turn with no facts has a single NULL join row.
        type Row = (Option<i64>, Option<i64>, Option<Vec<u8>>, Option<String>);
        let mut rows = sqlx::query_as::<_, Row>(
            "SELECT f.ordinal, f.fact_index, f.payload, f.item_id FROM turns t
             LEFT JOIN facts f ON f.turn=t.id AND f.ordinal IS NOT t.final_agent_ordinal
                 AND (f.ordinal,f.fact_index) > (?,?)
             WHERE t.rollout=? AND t.turn_id=? AND t.position=?
               AND NOT EXISTS (SELECT 1 FROM facts WHERE turn=t.id AND payload IS NULL
                               AND ordinal IS NOT t.final_agent_ordinal)
             ORDER BY f.ordinal,f.fact_index LIMIT ?",
        )
        .bind(ordinal)
        .bind(index)
        .bind(rollout.to_string())
        .bind(&turn.turn_id)
        .bind(position)
        .bind(limit as i64 + 1)
        .fetch(db?);
        let mut page: Option<ThreadTurnMetadataPage> = None;
        while let Some((ordinal, index, payload, source_item_id)) = rows.try_next().await.ok()? {
            let page = page.get_or_insert_default();
            let Some(ordinal) = ordinal else { break };
            if page.data.len() == limit {
                let cursor = match &turn.cursor {
                    Some(anchor) => Cursor::Thread(anchor.clone(), after, Some(rollout)),
                    None => Cursor::Turn(thread, turn.turn_id.clone(), after?),
                };
                page.next_cursor = Some(cursor.encode().ok()?);
                break;
            }
            page.data.push(ThreadMetadataEntry {
                turn_id: turn.turn_id.clone(),
                source_item_id,
                first_seen_ordinal: ordinal,
                record: serde_json::from_slice(&payload?).ok()?,
            });
            after = Some((ordinal, index?));
        }
        page
    }
}
