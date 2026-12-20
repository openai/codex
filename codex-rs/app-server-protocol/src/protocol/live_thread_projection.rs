//! Replay is best effort and only covers the current turn. Core allows
//! commands to keep running after their turn ends, so a reconnecting client
//! may receive output or `item/completed` without first seeing `item/started`.

use crate::protocol::common::ServerNotification;
use crate::protocol::thread_history::TurnItemIndex;
use crate::protocol::v2::ItemStartedNotification;
use crate::protocol::v2::McpToolCallStatus;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::ThreadItemEntry;
use crate::protocol::v2::ThreadItemPayload;
use crate::protocol::v2::Turn;
use crate::protocol::v2::TurnItemsView;
use crate::protocol::v2::TurnStartedNotification;
use crate::protocol::v2::TurnStatus;
use std::collections::HashSet;

// Keep the same amount of command output and truncation marker as codex-apps
// so reconnecting doesn't change what the user sees.
const COMMAND_OUTPUT_CHAR_LIMIT: usize = 20_000;
const TRUNCATED_OUTPUT_PREFIX: &str = "[output truncated]\n";

/// Controls how much completed assistant content remains in a live turn snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompletedAgentMessageRetention {
    /// Keep every completed assistant message unchanged.
    #[default]
    KeepAll,
    /// Keep the text and UI program only for the latest completed assistant message.
    KeepLatestText,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemRetention {
    All(CompletedAgentMessageRetention),
    InProgressOnly,
}

/// Tracks the current turn and its unfinished items for best-effort replay on reconnect.
pub struct LiveThreadProjection {
    current_turn: Option<LiveTurn>,
    retention: ItemRetention,
}

impl LiveThreadProjection {
    /// Keep all items until the turn ends. A long turn can hold large tool results in memory.
    /// App-server needs this for clients that request the whole running turn, because saved
    /// history can lag behind live events. Prefer [`Self::in_progress_items_only`] for replay.
    pub fn all_items() -> Self {
        Self {
            current_turn: None,
            retention: ItemRetention::All(CompletedAgentMessageRetention::KeepAll),
        }
    }

    /// Forget each item as soon as it completes. Use [`Self::in_progress_items`] to catch up.
    /// Turn snapshots report `NotLoaded` because they can't show the whole turn.
    pub fn in_progress_items_only() -> Self {
        Self {
            current_turn: None,
            retention: ItemRetention::InProgressOnly,
        }
    }

    /// Only applies to projections created with [`Self::all_items`].
    pub fn set_completed_agent_message_retention(
        &mut self,
        retention: CompletedAgentMessageRetention,
    ) {
        if let ItemRetention::All(policy) = &mut self.retention {
            *policy = retention;
        }
    }

    pub fn reset(&mut self) {
        self.current_turn = None;
    }

    /// Applies one canonical notification before it is sent to clients.
    pub fn observe(&mut self, notification: &ServerNotification) {
        match notification {
            ServerNotification::TurnStarted(notification) => {
                self.start_turn(notification, &notification.turn.id);
            }
            ServerNotification::TurnCompleted(notification) => {
                if self
                    .current_turn
                    .as_ref()
                    .is_some_and(|turn| turn.event_turn_id == notification.turn.id)
                {
                    self.reset();
                }
            }
            ServerNotification::ItemStarted(notification) => {
                self.upsert_item(
                    &notification.turn_id,
                    &notification.item,
                    /*completed*/ false,
                );
            }
            ServerNotification::ItemCompleted(notification) => {
                self.upsert_item(
                    &notification.turn_id,
                    &notification.item,
                    /*completed*/ true,
                );
            }
            ServerNotification::AgentMessageDelta(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::AgentMessage { text, .. } = &mut item.payload {
                        text.push_str(&notification.delta);
                    }
                });
            }
            ServerNotification::PlanDelta(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::Plan { text, .. } = &mut item.payload {
                        text.push_str(&notification.delta);
                    }
                });
            }
            ServerNotification::ReasoningSummaryTextDelta(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::Reasoning { summary, .. } = &mut item.payload {
                        append_indexed_text(
                            summary,
                            notification.summary_index,
                            &notification.delta,
                        );
                    }
                });
            }
            ServerNotification::ReasoningSummaryPartAdded(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::Reasoning { summary, .. } = &mut item.payload {
                        append_indexed_text(summary, notification.summary_index, "");
                    }
                });
            }
            ServerNotification::ReasoningTextDelta(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::Reasoning { content, .. } = &mut item.payload {
                        append_indexed_text(
                            content,
                            notification.content_index,
                            &notification.delta,
                        );
                    }
                });
            }
            ServerNotification::CommandExecutionOutputDelta(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::CommandExecution {
                        aggregated_output, ..
                    } = &mut item.payload
                    {
                        append_capped_command_output(aggregated_output, &notification.delta);
                    }
                });
            }
            ServerNotification::FileChangePatchUpdated(notification) => {
                self.update_item(&notification.turn_id, &notification.item_id, |item| {
                    if let ThreadItemPayload::FileChange { changes, .. } = &mut item.payload {
                        changes.clone_from(&notification.changes);
                    }
                });
            }
            ServerNotification::Error(notification) if !notification.will_retry => {
                if let Some(turn) = self
                    .current_turn
                    .as_mut()
                    .filter(|turn| turn.event_turn_id == notification.turn_id)
                {
                    turn.turn.status = TurnStatus::Failed;
                    turn.turn.error = Some(notification.error.clone());
                }
            }
            // These notifications do not change fields represented by ThreadItem. All other
            // notifications are unrelated to live item snapshots.
            _ => {}
        }
    }

    /// A delegate can announce its own turn while the host forwards items and completion
    /// under the parent ID. Preserve the announced ID in snapshots and the event ID in replay.
    pub fn start_turn(&mut self, notification: &TurnStartedNotification, event_turn_id: &str) {
        self.current_turn = Some(LiveTurn::new(
            notification,
            event_turn_id,
            self.retention != ItemRetention::InProgressOnly,
        ));
    }

    pub fn current_turn_id(&self) -> Option<&str> {
        self.current_turn.as_ref().map(|turn| turn.turn.id.as_str())
    }

    pub fn current_turn_snapshot(&self, items_view: TurnItemsView) -> Option<Turn> {
        let turn = self.current_turn.as_ref()?;
        let view = if self.retention != ItemRetention::InProgressOnly {
            items_view
        } else {
            TurnItemsView::NotLoaded
        };
        Some(snapshot(&turn.turn, view))
    }

    /// Empty text alone cannot distinguish an evicted message from an empty model response.
    pub fn evicted_agent_message_ids(&self) -> HashSet<String> {
        self.current_turn
            .as_ref()
            .map(|turn| turn.evicted_agent_message_ids.clone())
            .unwrap_or_default()
    }

    pub fn in_progress_items(&self) -> Vec<ItemStartedNotification> {
        let Some(live) = &self.current_turn else {
            return Vec::new();
        };
        live.turn
            .items
            .iter()
            .filter_map(|item| {
                let started_at_ms = item.started_at_ms?;
                item.completed_at_ms
                    .is_none()
                    .then(|| ItemStartedNotification {
                        item: item.clone(),
                        thread_id: live.thread_id.clone(),
                        turn_id: live.event_turn_id.clone(),
                        started_at_ms,
                    })
            })
            .collect()
    }

    pub fn in_progress_started_at_ms(&self, turn_id: &str, item_id: &str) -> Option<i64> {
        self.current_turn
            .as_ref()
            .filter(|turn| turn.event_turn_id == turn_id)
            .and_then(|turn| turn.item(item_id))
            .filter(|item| item.completed_at_ms.is_none())
            .and_then(|item| item.started_at_ms)
    }

    pub fn has_in_progress_item(&self, turn_id: &str, item_id: &str) -> bool {
        self.in_progress_started_at_ms(turn_id, item_id).is_some()
    }

    /// Drops completed MCP results that the active turn can recover in full by ID.
    pub fn release_saved_mcp_results(&mut self, entries: &[ThreadItemEntry]) {
        let Some(turn) = self.current_turn.as_mut() else {
            return;
        };
        for entry in entries {
            if entry.turn_id == turn.turn.id
                && let ThreadItemPayload::McpToolCall {
                    id,
                    status: McpToolCallStatus::Completed,
                    result: Some(saved),
                    ..
                } = &entry.item.payload
                && let Some(item) = turn.item_mut(id)
                && let ThreadItemPayload::McpToolCall {
                    status: McpToolCallStatus::Completed,
                    result,
                    ..
                } = &mut item.payload
                && result.as_ref() == Some(saved)
            {
                *result = None;
            }
        }
    }

    fn upsert_item(&mut self, turn_id: &str, item: &ThreadItem, completed: bool) {
        if let Some(turn) = self
            .current_turn
            .as_mut()
            .filter(|turn| turn.event_turn_id == turn_id)
        {
            if completed && self.retention == ItemRetention::InProgressOnly {
                turn.item_index.remove(&mut turn.turn.items, item.id());
            } else {
                turn.upsert_item(item.clone(), self.retention);
            }
        }
    }

    fn update_item(&mut self, turn_id: &str, item_id: &str, update: impl FnOnce(&mut ThreadItem)) {
        if let Some(item) = self
            .current_turn
            .as_mut()
            .filter(|turn| turn.event_turn_id == turn_id)
            .and_then(|turn| turn.item_mut(item_id))
        {
            update(item);
        }
    }
}

struct LiveTurn {
    thread_id: String,
    event_turn_id: String,
    turn: Turn,
    item_index: TurnItemIndex,
    evictable_agent_message_id: Option<String>,
    evicted_agent_message_ids: HashSet<String>,
}

impl LiveTurn {
    fn new(
        notification: &TurnStartedNotification,
        event_turn_id: &str,
        keep_completed: bool,
    ) -> Self {
        let turn = if keep_completed {
            snapshot(&notification.turn, TurnItemsView::Full)
        } else {
            let mut turn = snapshot(&notification.turn, TurnItemsView::NotLoaded);
            turn.items.extend(
                notification
                    .turn
                    .items
                    .iter()
                    .filter(|item| item.completed_at_ms.is_none())
                    .cloned(),
            );
            turn
        };
        Self {
            thread_id: notification.thread_id.clone(),
            event_turn_id: event_turn_id.to_owned(),
            turn,
            item_index: TurnItemIndex::default(),
            evictable_agent_message_id: None,
            evicted_agent_message_ids: HashSet::new(),
        }
    }

    fn item(&self, item_id: &str) -> Option<&ThreadItem> {
        let index = self.item_index.lookup(&self.turn.items, item_id)?;
        self.turn.items.get(index)
    }

    fn item_mut(&mut self, item_id: &str) -> Option<&mut ThreadItem> {
        let index = self.item_index.position(&self.turn.items, item_id)?;
        self.turn.items.get_mut(index)
    }

    fn upsert_item(&mut self, item: ThreadItem, retention: ItemRetention) {
        self.evicted_agent_message_ids.remove(item.id());
        let existing = self.item_index.position(&self.turn.items, item.id());
        if retention == ItemRetention::All(CompletedAgentMessageRetention::KeepLatestText)
            && item.completed_at_ms.is_some()
            && matches!(item.payload, ThreadItemPayload::AgentMessage { .. })
        {
            let corrected = existing.is_some_and(|index| {
                let previous = &self.turn.items[index];
                previous.completed_at_ms.is_some()
                    && matches!(previous.payload, ThreadItemPayload::AgentMessage { .. })
            });
            if corrected {
                if self.evictable_agent_message_id.as_deref() == Some(item.id()) {
                    self.evictable_agent_message_id = None;
                }
            } else if let Some(previous) = self
                .evictable_agent_message_id
                .replace(item.id().to_owned())
                && let Some(previous_item) = self.item_mut(&previous)
                && let ThreadItemPayload::AgentMessage {
                    text,
                    intelligent_ui,
                    ..
                } = &mut previous_item.payload
                && (!text.is_empty() || intelligent_ui.is_some())
            {
                *text = String::new();
                *intelligent_ui = None;
                self.evicted_agent_message_ids.insert(previous);
            }
        }
        if let Some(index) = existing {
            self.turn.items[index] = item;
        } else {
            self.item_index.push(&mut self.turn.items, item);
        }
    }
}

fn snapshot(turn: &Turn, items_view: TurnItemsView) -> Turn {
    Turn {
        items: items_view.project_items(&turn.items),
        items_view,
        id: turn.id.clone(),
        root_turn_id: turn.root_turn_id.clone(),
        client_turn_id: turn.client_turn_id.clone(),
        status: turn.status.clone(),
        error: turn.error.clone(),
        started_at: turn.started_at,
        completed_at: turn.completed_at,
        duration_ms: turn.duration_ms,
    }
}

fn append_indexed_text(parts: &mut Vec<String>, index: i64, delta: &str) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    // A malformed provider index could otherwise allocate millions of empty strings.
    if index >= 1024 {
        return;
    }
    if parts.len() <= index {
        parts.resize(index + 1, String::new());
    }
    parts[index].push_str(delta);
}

fn append_capped_command_output(output: &mut Option<String>, delta: &str) {
    if delta.is_empty() {
        return;
    }
    let output = output.get_or_insert_with(String::new);
    if let Some(start) = excess_output_bytes(delta) {
        output.clear();
        output.push_str(TRUNCATED_OUTPUT_PREFIX);
        output.push_str(&delta[start..]);
        return;
    }
    let truncated = output.starts_with(TRUNCATED_OUTPUT_PREFIX);
    output.push_str(delta);
    let prefix_len = if truncated {
        TRUNCATED_OUTPUT_PREFIX.len()
    } else {
        0
    };
    if let Some(start) = excess_output_bytes(&output[prefix_len..]) {
        output.replace_range(..prefix_len + start, TRUNCATED_OUTPUT_PREFIX);
    }
}

fn excess_output_bytes(text: &str) -> Option<usize> {
    if text.len() <= COMMAND_OUTPUT_CHAR_LIMIT {
        return None;
    }
    text.char_indices()
        .rev()
        .nth(COMMAND_OUTPUT_CHAR_LIMIT)
        .map(|(offset, ch)| offset + ch.len_utf8())
}

#[cfg(test)]
#[path = "live_thread_projection_tests.rs"]
mod tests;
