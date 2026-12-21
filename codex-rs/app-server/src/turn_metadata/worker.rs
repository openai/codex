//! Extract committed items in order. Only a continuous, successfully saved
//! turn can publish metadata when its completion arrives.

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use codex_app_server_protocol::FilePatch;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadTurnMetadataRecord;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::extract_turn_metadata;
use codex_protocol::ThreadId;
use codex_state::SqliteConfig;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::ThreadStore;
use codex_thread_store::TurnChange;
use codex_utils_path_uri::LegacyAppPathString;
use tokio::sync::mpsc;

use super::Contribution;
use super::TurnCache;
use super::TurnItem;

const MAX_REPEATED_ID_BYTES: usize = 256;

#[derive(Default)]
pub(super) struct ActiveTurn {
    pub(super) id: String,
    start: i64,
    next_byte: i64,
    pub(super) count: i64,
    prompt_id: Option<String>,
    // Only the snapshot after the final patch can supply counts at completion.
    cwd: Option<LegacyAppPathString>,
    pub(super) patches: Vec<FilePatch>,
    pub(super) counts_ready: bool,
}

impl TurnCache {
    pub(crate) fn start(sqlite: &SqliteConfig, store: &Arc<dyn ThreadStore>) -> Arc<Self> {
        let cache = Arc::new(Self::new(sqlite.clone()));
        let store: Arc<dyn Any + Send + Sync> = store.clone();
        let Ok(local) = store.downcast::<LocalThreadStore>() else {
            return cache;
        };
        let worker = cache.clone();
        tokio::spawn(async move {
            if !local.turn_metadata_enabled().await {
                return;
            }
            let (sender, mut receiver) = mpsc::channel(32);
            if !local.subscribe_turn_changes(move |change| {
                // Reserve the last slot for history rather than optional counts.
                if !matches!(change, TurnChange::FileEdits { .. }) || sender.capacity() > 1 {
                    let _ = sender.try_send(change);
                }
            }) {
                return;
            }
            let store = Arc::downgrade(&local);
            drop(local);
            let mut active = HashMap::new();
            while let Some(change) = receiver.recv().await {
                let Some(local) = store.upgrade() else { break };
                worker.apply(&local, &mut active, change).await;
            }
        });
        cache
    }

    async fn apply(
        &self,
        local: &LocalThreadStore,
        active: &mut HashMap<ThreadId, ActiveTurn>,
        change: TurnChange,
    ) {
        let (rollout, range, changes) = match change {
            TurnChange::Deleted(id) => {
                active.remove(&id);
                let _ = self.delete(id).await;
                return;
            }
            TurnChange::Updated {
                rollout,
                range,
                changes,
            } => (rollout, range, changes),
            TurnChange::FileEdits {
                rollout,
                turn_id,
                edits,
            } => {
                if let Some(turn) = active.get_mut(&rollout).filter(|turn| turn.id == turn_id) {
                    turn.counts_ready = FilePatch::finish(&mut turn.patches, edits).is_some();
                }
                return;
            }
        };
        // A full queue or another writer can skip a replacement without
        // changing the stored item count. Never continue across a byte gap.
        let mut current = active
            .remove(&rollout)
            .filter(|turn| turn.next_byte == range.start);
        let mut items = Vec::new();
        for (ordinal, change) in changes {
            for turn in change.changed_turns {
                if matches!(turn.status, TurnStatus::InProgress) {
                    if current.as_ref().is_none_or(|t| t.id != turn.turn_id) {
                        items.clear();
                        current = Some(ActiveTurn {
                            id: turn.turn_id,
                            start: ordinal,
                            ..Default::default()
                        });
                    }
                    continue;
                }
                let Some(done) = current.take_if(|t| t.id == turn.turn_id) else {
                    continue;
                };
                let batch = std::mem::take(&mut items);
                if matches!(turn.status, TurnStatus::Completed)
                    && let Ok(Some(position)) = local
                        .completed_turn_metadata(
                            rollout,
                            &done.id,
                            done.start,
                            ordinal,
                            done.count,
                            done.prompt_id.as_deref(),
                        )
                        .await
                {
                    let _ = self.save(rollout, &done, batch, Some(position)).await;
                }
            }
            for item in change.changed_items {
                let Some(turn) = current.as_mut().filter(|turn| turn.id == item.turn_id) else {
                    continue;
                };
                turn.count += 1;
                if matches!(item.item.payload, ThreadItemPayload::FileChange { .. }) {
                    let Some(patch) = FilePatch::new(item.item, ordinal, turn.cwd.clone()) else {
                        current = None;
                        continue;
                    };
                    turn.patches.push(patch);
                    turn.counts_ready = false;
                    continue;
                }
                let payload = item.item.payload;
                if let ThreadItemPayload::CommandExecution { cwd, .. } = &payload {
                    turn.cwd = Some(cwd.clone());
                }
                // Only the history writer knows whether a first tool output delivered a
                // prompt. Completion must confirm that exact ID before we can publish.
                let in_summary = turn.prompt_id.is_none()
                    && (matches!(payload, ThreadItemPayload::UserMessage { .. })
                        || (turn.count == 1
                            && matches!(payload, ThreadItemPayload::FunctionCallOutput { .. })));
                if in_summary {
                    turn.prompt_id = Some(payload.id().to_owned());
                }
                items.push(TurnItem {
                    ordinal,
                    payload,
                    in_summary,
                });
            }
        }
        if let Some(mut turn) = current
            && (items.is_empty()
                || self
                    .save(rollout, &turn, items, /*completion*/ None)
                    .await
                    .is_ok())
        {
            turn.next_byte = range.end;
            active.insert(rollout, turn);
        }
    }
}

pub(super) async fn extract_item_metadata(
    items: Vec<TurnItem>,
    turn_id: &str,
) -> Result<Vec<Contribution>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let turn_id = turn_id.to_owned();
    tokio::task::spawn_blocking(move || {
        items
            .into_iter()
            .filter(|item| {
                !(item.in_summary
                    && matches!(item.payload, ThreadItemPayload::FunctionCallOutput { .. }))
            })
            .map(|item| {
                let item_id = item.payload.id().to_owned();
                // Each inline image repeats these IDs, including the client ID in its source key.
                let oversized_ids = turn_id.len() > MAX_REPEATED_ID_BYTES
                    || item_id.len() > MAX_REPEATED_ID_BYTES
                    || matches!(&item.payload, ThreadItemPayload::UserMessage {
                        client_id: Some(id), ..
                    } if id.len() > MAX_REPEATED_ID_BYTES);
                let refs = if item.in_summary || oversized_ids {
                    Vec::new()
                } else {
                    crate::thread_image_references::metadata_refs(&turn_id, &item.payload)
                };
                // The cache stores the item ID on every fact. Bound the
                // repeated ID size without capping the number of facts.
                let mut records = extract_turn_metadata(item.payload, item.in_summary)
                    .filter(|facts| facts.len() <= 1 || item_id.len() <= MAX_REPEATED_ID_BYTES);
                if let Some(records) = &mut records {
                    for reference in refs {
                        match records.get_mut(reference.index as usize) {
                            Some(ThreadTurnMetadataRecord::SteerInlineImage {
                                image_ref, ..
                            }) => *image_ref = Some(reference),
                            Some(ThreadTurnMetadataRecord::GeneratedImage(image)) => {
                                image.image_ref = Some(reference)
                            }
                            _ => {}
                        }
                    }
                }
                Ok(Contribution {
                    ordinal: item.ordinal,
                    item_id,
                    records: serde_json::to_string(&records)?,
                })
            })
            .collect()
    })
    .await?
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
