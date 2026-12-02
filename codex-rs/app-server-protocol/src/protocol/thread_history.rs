use crate::protocol::item_builders::build_command_execution_begin_item;
use crate::protocol::item_builders::build_command_execution_end_item;
use crate::protocol::item_builders::build_file_change_approval_request_item;
use crate::protocol::item_builders::build_file_change_begin_item;
use crate::protocol::item_builders::build_file_change_end_item;
use crate::protocol::item_builders::build_item_from_guardian_event;
use crate::protocol::item_builders::review_output_text;
use crate::protocol::v2::AgentMessageModeration;
use crate::protocol::v2::CollabAgentState;
use crate::protocol::v2::CollabAgentTool;
use crate::protocol::v2::CollabAgentToolCallStatus;
use crate::protocol::v2::CommandExecutionStatus;
use crate::protocol::v2::DynamicToolCallOutputContentItem;
use crate::protocol::v2::DynamicToolCallStatus;
use crate::protocol::v2::ImageReference;
use crate::protocol::v2::McpToolCallAppContext;
use crate::protocol::v2::McpToolCallError;
use crate::protocol::v2::McpToolCallResult;
use crate::protocol::v2::McpToolCallStatus;
use crate::protocol::v2::ThreadItem;
use crate::protocol::v2::ThreadItemEntry;
use crate::protocol::v2::ThreadItemPayload;
use crate::protocol::v2::Turn;
use crate::protocol::v2::TurnError as V2TurnError;
use crate::protocol::v2::TurnError;
use crate::protocol::v2::TurnItemsView;
use crate::protocol::v2::TurnStatus;
use crate::protocol::v2::UserInput;
#[cfg(test)]
use crate::protocol::v2::WebSearchAction;
use crate::protocol::v2::WebSearchItem;
use crate::protocol::v2::web_search_action_from_core;
use codex_extension_items::image_generation::GeneratedImageRef;
#[cfg(test)]
use codex_extension_items::image_generation::ImageGenerationInputImage;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::items::parse_hook_prompt_message;
use codex_protocol::protocol::AgentMessageEvent;
use codex_protocol::protocol::AgentReasoningEvent;
use codex_protocol::protocol::AgentReasoningRawContentEvent;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::ContextCompactedEvent;
use codex_protocol::protocol::DynamicToolCallResponseEvent;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecCommandBeginEvent;
use codex_protocol::protocol::ExecCommandEndEvent;
use codex_protocol::protocol::GuardianAssessmentEvent;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::ImageGenerationBeginEvent;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ItemStartedEvent;
use codex_protocol::protocol::McpToolCallBeginEvent;
use codex_protocol::protocol::McpToolCallEndEvent;
use codex_protocol::protocol::PatchApplyBeginEvent;
use codex_protocol::protocol::PatchApplyEndEvent;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadRolledBackEvent;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::UserMessageAudioKind;
use codex_protocol::protocol::UserMessageEvent;
use codex_protocol::protocol::UserMessageImageKind;
use codex_protocol::protocol::ViewImageToolCallEvent;
use codex_protocol::protocol::WebSearchBeginEvent;
use codex_protocol::protocol::WebSearchEndEvent;
#[cfg(test)]
use codex_protocol::review_format::REVIEW_FALLBACK_MESSAGE;
use codex_rollout::CompactedItem;
use codex_rollout::RolloutItem;
use std::collections::HashMap;
use tracing::warn;
use uuid::Uuid;

#[cfg(test)]
use crate::protocol::v2::CommandAction;
#[cfg(test)]
use crate::protocol::v2::FileUpdateChange;
#[cfg(test)]
use crate::protocol::v2::PatchApplyStatus;
#[cfg(test)]
use crate::protocol::v2::PatchChangeKind;
#[cfg(test)]
use codex_protocol::protocol::ExecCommandStatus as CoreExecCommandStatus;
#[cfg(test)]
use codex_protocol::protocol::PatchApplyStatus as CorePatchApplyStatus;

/// Convert persisted [`RolloutItem`] entries into a sequence of [`Turn`] values.
///
/// When available, this uses `TurnContext.turn_id` as the canonical turn id so
/// resumed/rebuilt thread history preserves the original turn identifiers.
pub fn build_turns_from_rollout_items(items: &[RolloutItem]) -> Vec<Turn> {
    let mut builder = ThreadHistoryBuilder::new();
    for item in items {
        builder.handle_rollout_item(item);
    }
    builder.finish()
}

#[derive(Default)]
struct ItemTimes {
    started_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
}

impl ItemTimes {
    // Legacy events deserialize an omitted integer timestamp as zero. Leave the
    // item untimed in that case so replay never shows a date in 1970.
    fn legacy_start(started_at_ms: i64) -> Self {
        Self {
            started_at_ms: (started_at_ms != 0).then_some(started_at_ms),
            ..Self::default()
        }
    }

    fn legacy_completion(completed_at_ms: i64) -> Self {
        Self {
            completed_at_ms: (completed_at_ms != 0).then_some(completed_at_ms),
            ..Self::default()
        }
    }
}

fn history_items_with_times(
    items: Vec<ThreadItemPayload>,
    times: &HashMap<String, ItemTimes>,
) -> Vec<ThreadItem> {
    items
        .into_iter()
        .map(|payload| {
            let times = times.get(payload.id());
            ThreadItem {
                started_at_ms: times.and_then(|t| t.started_at_ms),
                completed_at_ms: times.and_then(|t| t.completed_at_ms),
                payload,
            }
        })
        .collect()
}

/// A materialized `ThreadItem` snapshot that changed while handling one input.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadHistoryItemChange {
    pub turn_id: String,
    pub item: ThreadItem,
}

/// Turn metadata for history projection and snapshots that do not need items.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadHistoryTurnMetadata {
    pub turn_id: String,
    pub root_turn_id: Option<String>,
    pub status: TurnStatus,
    pub error: Option<TurnError>,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub duration_ms: Option<i64>,
}

/// Incremental changes produced by opt-in `ThreadHistoryBuilder` handlers.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ThreadHistoryChangeSet {
    pub changed_items: Vec<ThreadHistoryItemChange>,
    pub changed_turns: Vec<ThreadHistoryTurnMetadata>,
    pub removed_turn_ids: Vec<String>,
}

impl ThreadHistoryChangeSet {
    pub fn is_empty(&self) -> bool {
        self.changed_items.is_empty()
            && self.changed_turns.is_empty()
            && self.removed_turn_ids.is_empty()
    }
}

impl From<ThreadHistoryTurnMetadata> for Turn {
    /// Builds a wire turn whose items have not been loaded.
    fn from(value: ThreadHistoryTurnMetadata) -> Self {
        Self {
            id: value.turn_id,
            root_turn_id: value.root_turn_id,
            items: Vec::new(),
            items_view: TurnItemsView::NotLoaded,
            error: value.error,
            status: value.status,
            started_at: value.started_at,
            completed_at: value.completed_at,
            duration_ms: value.duration_ms,
        }
    }
}

impl ThreadHistoryTurnMetadata {
    fn from_pending_turn(turn: &PendingTurn) -> Self {
        Self {
            turn_id: turn.id.clone(),
            root_turn_id: turn.root_turn_id.clone(),
            status: turn.status.clone(),
            error: turn.error.clone(),
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            duration_ms: turn.duration_ms,
        }
    }
}

/// Coalesces per-rollout-item changes into an end-of-batch view. It preserves
/// first-change order while replacing repeated item/turn snapshots with their
/// latest value, and drops accumulated changes for turns removed by rollback.
#[derive(Default)]
struct ThreadHistoryChangeAccumulator {
    changed_items: Vec<Option<ThreadHistoryItemChange>>,
    changed_item_indexes: HashMap<(String, String), usize>,
    changed_turns: Vec<Option<ThreadHistoryTurnMetadata>>,
    changed_turn_indexes: HashMap<String, usize>,
    removed_turn_ids: Vec<String>,
    removed_turn_indexes: HashMap<String, usize>,
}

impl ThreadHistoryChangeAccumulator {
    fn push(&mut self, changes: ThreadHistoryChangeSet) {
        for turn_id in changes.removed_turn_ids {
            self.push_removed_turn_id(turn_id);
        }
        for item_change in changes.changed_items {
            self.push_item_change(item_change);
        }
        for turn_change in changes.changed_turns {
            self.push_turn_change(turn_change);
        }
    }

    fn finish(self) -> ThreadHistoryChangeSet {
        ThreadHistoryChangeSet {
            changed_items: self.changed_items.into_iter().flatten().collect(),
            changed_turns: self.changed_turns.into_iter().flatten().collect(),
            removed_turn_ids: self.removed_turn_ids,
        }
    }

    fn push_item_change(&mut self, change: ThreadHistoryItemChange) {
        let key = (change.turn_id.clone(), change.item.id().to_string());
        if let Some(index) = self.changed_item_indexes.get(&key).copied() {
            self.changed_items[index] = Some(change);
            return;
        }

        self.changed_item_indexes
            .insert(key, self.changed_items.len());
        self.changed_items.push(Some(change));
    }

    fn push_turn_change(&mut self, change: ThreadHistoryTurnMetadata) {
        if let Some(index) = self.changed_turn_indexes.get(&change.turn_id).copied() {
            self.changed_turns[index] = Some(change);
            return;
        }

        self.changed_turn_indexes
            .insert(change.turn_id.clone(), self.changed_turns.len());
        self.changed_turns.push(Some(change));
    }

    fn push_removed_turn_id(&mut self, turn_id: String) {
        if !self.removed_turn_indexes.contains_key(&turn_id) {
            self.removed_turn_indexes
                .insert(turn_id.clone(), self.removed_turn_ids.len());
            self.removed_turn_ids.push(turn_id.clone());
        }

        if let Some(index) = self.changed_turn_indexes.remove(&turn_id) {
            self.changed_turns[index] = None;
        }

        let removed_item_keys: Vec<(String, String)> = self
            .changed_item_indexes
            .keys()
            .filter(|(item_turn_id, _)| item_turn_id == &turn_id)
            .cloned()
            .collect();
        for key in removed_item_keys {
            if let Some(index) = self.changed_item_indexes.remove(&key) {
                self.changed_items[index] = None;
            }
        }
    }
}

pub struct ThreadHistoryBuilder {
    // Retain the builder representation so late completions can reuse each
    // finished turn's item index without adding it to the public Turn type.
    turns: Vec<PendingTurn>,
    current_turn: Option<PendingTurn>,
    next_item_index: i64,
    current_rollout_index: usize,
    next_rollout_index: usize,
    active_change_set: Option<ThreadHistoryChangeSet>,
}

impl Default for ThreadHistoryBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadHistoryBuilder {
    pub fn new() -> Self {
        Self {
            turns: Vec::new(),
            current_turn: None,
            next_item_index: 1,
            current_rollout_index: 0,
            next_rollout_index: 0,
            active_change_set: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn finish(mut self) -> Vec<Turn> {
        self.finish_current_turn();
        self.turns.into_iter().map(Turn::from).collect()
    }

    pub fn active_turn_snapshot(&self) -> Option<Turn> {
        self.active_turn_snapshot_with_items_view(TurnItemsView::Full)
    }

    /// Snapshots the active or last finished turn, copying only the requested items.
    pub fn active_turn_snapshot_with_items_view(&self, items_view: TurnItemsView) -> Option<Turn> {
        self.current_turn
            .as_ref()
            .or_else(|| self.turns.last())
            .map(|turn| turn.snapshot(items_view))
    }

    /// Snapshots active turn metadata without cloning its items.
    /// Like the full snapshot, falls back to the last finished turn.
    pub fn active_turn_metadata_snapshot(&self) -> Option<ThreadHistoryTurnMetadata> {
        self.current_turn
            .as_ref()
            .or_else(|| self.turns.last())
            .map(ThreadHistoryTurnMetadata::from_pending_turn)
    }

    /// Returns the id of the active turn without materializing its items.
    pub fn active_turn_id(&self) -> Option<&str> {
        self.current_turn
            .as_ref()
            .map(|turn| turn.id.as_str())
            .or_else(|| self.turns.last().map(|turn| turn.id.as_str()))
    }

    pub fn turn_snapshot(&self, turn_id: &str) -> Option<Turn> {
        self.current_turn
            .as_ref()
            .filter(|turn| turn.id == turn_id)
            .map(Turn::from)
            .or_else(|| {
                self.turns
                    .iter()
                    .find(|turn| turn.id == turn_id)
                    .map(Turn::from)
            })
    }

    /// Returns the index of the active turn snapshot within the finished turn list.
    ///
    /// When a turn is still open, this is the index it will occupy after
    /// `finish`. When no turn is open, it is the index of the last finished turn.
    pub fn active_turn_position(&self) -> Option<usize> {
        if self.current_turn.is_some() {
            Some(self.turns.len())
        } else if self.turns.is_empty() {
            None
        } else {
            Some(self.turns.len() - 1)
        }
    }

    pub fn has_active_turn(&self) -> bool {
        self.current_turn.is_some()
    }

    pub fn active_turn_id_if_explicit(&self) -> Option<String> {
        self.current_turn
            .as_ref()
            .filter(|turn| turn.opened_explicitly)
            .map(|turn| turn.id.clone())
    }

    pub fn active_turn_start_index(&self) -> Option<usize> {
        self.current_turn
            .as_ref()
            .map(|turn| turn.rollout_start_index)
    }

    /// Keeps the latest assistant item in memory for live summaries. Full reconnects
    /// load older text from history. Rollout replay uses the regular reducer.
    pub fn handle_live_paginated_event(&mut self, event: &EventMsg) {
        let previous_len = self
            .current_turn
            .as_ref()
            .map_or(0, |turn| turn.items.len());
        self.handle_event_for_history_mode(event, ThreadHistoryMode::Paginated);
        if let EventMsg::ItemCompleted(completed) = event
            && let codex_protocol::items::TurnItem::AgentMessage(item) = &completed.item
            && let Some(turn) = self
                .current_turn
                .as_mut()
                .filter(|turn| turn.id == completed.turn_id)
        {
            if turn.items.len() > previous_len {
                if let Some(index) = turn.evictable_agent_item.replace(previous_len)
                    && let ThreadItemPayload::AgentMessage { text, .. } = &mut turn.items[index]
                {
                    *text = String::new();
                }
            } else if turn
                .evictable_agent_item
                .is_some_and(|index| turn.items[index].id() == item.id)
            {
                // A read by ID could still find the prior version of a corrected item.
                turn.evictable_agent_item = None;
            }
        }
    }

    /// Drops only completed MCP results that the active turn can recover in full by ID.
    pub fn release_saved_mcp_results(&mut self, entries: &[ThreadItemEntry]) {
        let Some(turn) = self.current_turn.as_mut() else {
            return;
        };
        for entry in entries {
            if entry.turn_id == turn.id
                && let ThreadItemPayload::McpToolCall {
                    id,
                    status: McpToolCallStatus::Completed,
                    result: Some(saved),
                    ..
                } = &entry.item.payload
                && let Some(index) = turn.item_index.position(&turn.items, id)
                && let ThreadItemPayload::McpToolCall {
                    status: McpToolCallStatus::Completed,
                    result,
                    ..
                } = &mut turn.items[index]
                && result.as_ref() == Some(saved)
            {
                *result = None;
            }
        }
    }

    /// Shared reducer for persisted rollout replay and in-memory current-turn
    /// tracking used by running thread resume/rejoin.
    ///
    /// This function should handle all EventMsg variants that can be persisted in a rollout file.
    /// See `persisted_rollout_item` in `codex-rs/rollout/src/policy.rs`.
    pub fn handle_event(&mut self, event: &EventMsg) {
        self.handle_event_for_history_mode(event, ThreadHistoryMode::Legacy);
    }

    /// Paginated live history uses canonical items when Core's compatibility
    /// events omit their IDs. Legacy rollouts have only the compatibility events.
    pub fn handle_event_for_history_mode(&mut self, event: &EventMsg, mode: ThreadHistoryMode) {
        match event {
            EventMsg::UserMessage(_)
            | EventMsg::AgentMessage(_)
            | EventMsg::AgentReasoning(_)
            | EventMsg::AgentReasoningRawContent(_)
            | EventMsg::ContextCompacted(_)
                if mode == ThreadHistoryMode::Paginated => {}
            EventMsg::UserMessage(payload) => self.handle_user_message(payload),
            EventMsg::AgentMessage(payload) => self.handle_agent_message(payload),
            EventMsg::AgentReasoning(payload) => self.handle_agent_reasoning(payload),
            EventMsg::AgentReasoningRawContent(payload) => {
                self.handle_agent_reasoning_raw_content(payload)
            }
            EventMsg::WebSearchBegin(payload) => self.handle_web_search_begin(payload),
            EventMsg::WebSearchEnd(payload) => self.handle_web_search_end(payload),
            EventMsg::ExecCommandBegin(payload) => self.handle_exec_command_begin(payload),
            EventMsg::ExecCommandEnd(payload) => self.handle_exec_command_end(payload),
            EventMsg::GuardianAssessment(payload) => self.handle_guardian_assessment(payload),
            EventMsg::ApplyPatchApprovalRequest(payload) => {
                self.handle_apply_patch_approval_request(payload)
            }
            EventMsg::PatchApplyBegin(payload) => self.handle_patch_apply_begin(payload),
            EventMsg::PatchApplyEnd(payload) => self.handle_patch_apply_end(payload),
            EventMsg::DynamicToolCallRequest(payload) => {
                self.handle_dynamic_tool_call_request(payload)
            }
            EventMsg::DynamicToolCallResponse(payload) => {
                self.handle_dynamic_tool_call_response(payload)
            }
            EventMsg::McpToolCallBegin(payload) => self.handle_mcp_tool_call_begin(payload),
            EventMsg::McpToolCallEnd(payload) => self.handle_mcp_tool_call_end(payload),
            EventMsg::ViewImageToolCall(payload) => self.handle_view_image_tool_call(payload),
            EventMsg::ImageGenerationBegin(payload) => self.handle_image_generation_begin(payload),
            EventMsg::ImageGenerationEnd(payload) => self.handle_image_generation_end(payload),
            EventMsg::CollabAgentSpawnBegin(payload) => {
                self.handle_collab_agent_spawn_begin(payload)
            }
            EventMsg::CollabAgentSpawnEnd(payload) => self.handle_collab_agent_spawn_end(payload),
            EventMsg::CollabAgentInteractionBegin(payload) => {
                self.handle_collab_agent_interaction_begin(payload)
            }
            EventMsg::CollabAgentInteractionEnd(payload) => {
                self.handle_collab_agent_interaction_end(payload)
            }
            EventMsg::SubAgentActivity(payload) => self.handle_sub_agent_activity(payload),
            EventMsg::CollabWaitingBegin(payload) => self.handle_collab_waiting_begin(payload),
            EventMsg::CollabWaitingEnd(payload) => self.handle_collab_waiting_end(payload),
            EventMsg::CollabCloseBegin(payload) => self.handle_collab_close_begin(payload),
            EventMsg::CollabCloseEnd(payload) => self.handle_collab_close_end(payload),
            EventMsg::CollabResumeBegin(payload) => self.handle_collab_resume_begin(payload),
            EventMsg::CollabResumeEnd(payload) => self.handle_collab_resume_end(payload),
            EventMsg::ContextCompacted(payload) => self.handle_context_compacted(payload),
            EventMsg::EnteredReviewMode(payload) => self.handle_entered_review_mode(payload),
            EventMsg::ExitedReviewMode(payload) => self.handle_exited_review_mode(payload),
            EventMsg::ItemStarted(payload) => self.handle_item_started(payload, mode),
            EventMsg::ItemCompleted(payload) => self.handle_item_completed(payload, mode),
            EventMsg::HookStarted(_) | EventMsg::HookCompleted(_) => {}
            EventMsg::Error(payload) => self.handle_error(payload),
            EventMsg::TokenCount(_) => {}
            EventMsg::ThreadRolledBack(payload) => self.handle_thread_rollback(payload),
            EventMsg::TurnAborted(payload) => self.handle_turn_aborted(payload),
            EventMsg::TurnStarted(payload) => self.handle_turn_started(payload),
            EventMsg::TurnComplete(payload) => self.handle_turn_complete(payload),
            _ => {}
        }
    }

    pub fn handle_rollout_item(&mut self, item: &RolloutItem) {
        self.current_rollout_index = self.next_rollout_index;
        self.next_rollout_index += 1;
        match item {
            RolloutItem::EventMsg { event, .. } => {
                self.handle_event(event);
            }
            RolloutItem::Compacted(payload) => self.handle_compacted(payload),
            RolloutItem::ResponseItem(item) => self.handle_response_item(&item.item),
            RolloutItem::InterAgentCommunication(_)
            | RolloutItem::InterAgentCommunicationMetadata { .. }
            | RolloutItem::TurnContext(_)
            | RolloutItem::TokenUsageRecord(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::RealtimeItem(_)
            | RolloutItem::RetainedContext(_)
            | RolloutItem::SecurityRiskScore(_)
            | RolloutItem::DynamicToolsUpdated { .. }
            | RolloutItem::SessionMeta(_) => {}
        }
    }

    /// Handles one event and returns the materialized items or turn metadata
    /// changed by that event.
    pub fn handle_event_with_changes(&mut self, event: &EventMsg) -> ThreadHistoryChangeSet {
        self.collect_changes(|builder| builder.handle_event(event))
    }

    /// Handles a rollout item and returns the materialized items or turn metadata
    /// changed by that one append.
    pub fn handle_rollout_item_with_changes(
        &mut self,
        item: &RolloutItem,
    ) -> ThreadHistoryChangeSet {
        self.collect_changes(|builder| builder.handle_rollout_item(item))
    }

    /// Handles rollout items in order and returns a coalesced end-of-batch
    /// change set. Multiple changes to the same item or turn are deduplicated
    /// so only the latest snapshot is emitted.
    pub fn handle_rollout_items_with_changes(
        &mut self,
        items: &[RolloutItem],
    ) -> ThreadHistoryChangeSet {
        let mut accumulator = ThreadHistoryChangeAccumulator::default();
        for item in items {
            accumulator.push(self.handle_rollout_item_with_changes(item));
        }
        accumulator.finish()
    }

    fn collect_changes(&mut self, handle: impl FnOnce(&mut Self)) -> ThreadHistoryChangeSet {
        debug_assert!(self.active_change_set.is_none());
        self.active_change_set = Some(ThreadHistoryChangeSet::default());
        handle(self);
        let mut changes = self.active_change_set.take().unwrap_or_default();
        // Canonical events can record times after updating the payload. Publish
        // the same lifecycle times a turn snapshot would return after this event.
        for change in &mut changes.changed_items {
            if let Some(times) = self
                .turn_mut(&change.turn_id)
                .and_then(|turn| turn.item_times.get(change.item.id()))
            {
                change.item.started_at_ms = times.started_at_ms;
                change.item.completed_at_ms = times.completed_at_ms;
            }
        }
        changes
    }

    fn handle_response_item(&mut self, item: &codex_protocol::models::ResponseItem) {
        let codex_protocol::models::ResponseItem::Message {
            role, content, id, ..
        } = item
        else {
            return;
        };

        if role != "user" {
            return;
        }

        let Some(hook_prompt) = parse_hook_prompt_message(id.as_deref(), content) else {
            return;
        };

        self.push_item_in_current_turn(ThreadItemPayload::HookPrompt {
            id: hook_prompt.id,
            fragments: hook_prompt
                .fragments
                .into_iter()
                .map(crate::protocol::v2::HookPromptFragment::from)
                .collect(),
        });
    }

    fn handle_user_message(&mut self, payload: &UserMessageEvent) {
        // User messages should stay in explicitly opened turns. For backward
        // compatibility with older streams that did not open turns explicitly,
        // close any implicit/inactive turn and start a fresh one for this input.
        if let Some(turn) = self.current_turn.as_ref()
            && !turn.opened_explicitly
            && !(turn.saw_compaction && turn.items.is_empty())
        {
            self.finish_current_turn();
        }
        let id = self.next_item_id();
        let content = self.build_user_inputs(payload);
        self.push_item_in_current_turn(ThreadItemPayload::UserMessage {
            id,
            client_id: payload.client_id.clone(),
            content,
        });
    }

    fn handle_agent_message(&mut self, payload: &AgentMessageEvent) {
        if payload.message.is_empty() {
            return;
        }

        let legacy_id = self.next_item_id();
        let id = payload
            .moderation
            .as_ref()
            .map_or(legacy_id, |decision| decision.item_id.clone());
        self.push_item_in_current_turn(ThreadItemPayload::AgentMessage {
            moderation: payload
                .moderation
                .as_ref()
                .map(|decision| AgentMessageModeration {
                    prompt_wellbeing_results: decision.prompt_wellbeing_results.clone(),
                    moderated: decision.moderated,
                    display: decision.display.clone(),
                }),
            id,
            text: payload.message.clone(),
            phase: payload.phase.clone(),
            memory_citation: payload.memory_citation.clone().map(Into::into),
            delivery: payload.delivery,
            questions: payload.questions.clone(),
        });
    }

    fn handle_agent_reasoning(&mut self, payload: &AgentReasoningEvent) {
        if payload.text.is_empty() {
            return;
        }

        // If the last item is a reasoning item, add the new text to the summary.
        let existing_item_change = {
            let tracking_changes = self.is_tracking_changes();
            let turn = self.ensure_turn();
            if let Some(ThreadItemPayload::Reasoning { summary, .. }) = turn.items.last_mut() {
                summary.push(payload.text.clone());
                let changed_item = if tracking_changes {
                    turn.items
                        .last()
                        .cloned()
                        .map(|item| (turn.id.clone(), item))
                } else {
                    None
                };
                Some(changed_item)
            } else {
                None
            }
        };
        if let Some(changed_item) = existing_item_change {
            if let Some((turn_id, item)) = changed_item {
                self.record_changed_item(turn_id, item);
            }
            return;
        }

        // Otherwise, create a new reasoning item.
        let id = self.next_item_id();
        self.push_item_in_current_turn(ThreadItemPayload::Reasoning {
            id,
            summary: vec![payload.text.clone()],
            content: Vec::new(),
        });
    }

    fn handle_agent_reasoning_raw_content(&mut self, payload: &AgentReasoningRawContentEvent) {
        if payload.text.is_empty() {
            return;
        }

        // If the last item is a reasoning item, add the new text to the content.
        let existing_item_change = {
            let tracking_changes = self.is_tracking_changes();
            let turn = self.ensure_turn();
            if let Some(ThreadItemPayload::Reasoning { content, .. }) = turn.items.last_mut() {
                content.push(payload.text.clone());
                let changed_item = if tracking_changes {
                    turn.items
                        .last()
                        .cloned()
                        .map(|item| (turn.id.clone(), item))
                } else {
                    None
                };
                Some(changed_item)
            } else {
                None
            }
        };
        if let Some(changed_item) = existing_item_change {
            if let Some((turn_id, item)) = changed_item {
                self.record_changed_item(turn_id, item);
            }
            return;
        }

        // Otherwise, create a new reasoning item.
        let id = self.next_item_id();
        self.push_item_in_current_turn(ThreadItemPayload::Reasoning {
            id,
            summary: Vec::new(),
            content: vec![payload.text.clone()],
        });
    }

    fn handle_item_started(&mut self, payload: &ItemStartedEvent, mode: ThreadHistoryMode) {
        self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item);
        self.record_item_times(
            &payload.turn_id,
            &payload.item,
            Some(payload.started_at_ms),
            /*completed_at_ms*/ None,
            mode,
        );
    }

    fn handle_item_completed(&mut self, payload: &ItemCompletedEvent, mode: ThreadHistoryMode) {
        if mode == ThreadHistoryMode::Paginated && has_idless_legacy_copy(&payload.item) {
            let item = ThreadItemPayload::from(payload.item.clone());
            if !matches!(&item, ThreadItemPayload::AgentMessage { text, .. } if text.is_empty()) {
                self.upsert_item_in_turn_id(&payload.turn_id, item);
            }
        } else {
            self.handle_materialized_item_lifecycle(&payload.turn_id, &payload.item);
        }
        self.record_item_times(
            &payload.turn_id,
            &payload.item,
            payload.started_at_ms,
            (payload.completed_at_ms != 0).then_some(payload.completed_at_ms),
            mode,
        );
    }

    fn record_item_times(
        &mut self,
        turn_id: &str,
        item: &codex_protocol::items::TurnItem,
        started_at_ms: Option<i64>,
        completed_at_ms: Option<i64>,
        mode: ThreadHistoryMode,
    ) {
        // The compatibility events for these items assign synthetic IDs. A matching
        // ID string alone cannot establish that a timestamp belongs to that item.
        let keeps_item_id = mode == ThreadHistoryMode::Paginated || !has_idless_legacy_copy(item);
        if keeps_item_id && let Some(turn) = self.turn_mut(turn_id) {
            turn.record_item_times(
                &item.id(),
                ItemTimes {
                    started_at_ms,
                    completed_at_ms,
                },
            );
        }
    }

    fn handle_materialized_item_lifecycle(
        &mut self,
        turn_id: &str,
        item: &codex_protocol::items::TurnItem,
    ) {
        let is_review_mode_item = matches!(
            item,
            codex_protocol::items::TurnItem::EnteredReviewMode(_)
                | codex_protocol::items::TurnItem::ExitedReviewMode(_)
        );
        let should_upsert = match item {
            codex_protocol::items::TurnItem::Plan(plan) => !plan.text.is_empty(),
            codex_protocol::items::TurnItem::HookPrompt(_)
            | codex_protocol::items::TurnItem::FunctionCallOutput(_)
            | codex_protocol::items::TurnItem::CommandExecution(_)
            | codex_protocol::items::TurnItem::DynamicToolCall(_)
            | codex_protocol::items::TurnItem::CollabAgentToolCall(_)
            | codex_protocol::items::TurnItem::SubAgentActivity(_)
            | codex_protocol::items::TurnItem::Extension(_)
            | codex_protocol::items::TurnItem::EnteredReviewMode(_)
            | codex_protocol::items::TurnItem::ExitedReviewMode(_) => true,
            codex_protocol::items::TurnItem::UserMessage(_)
            | codex_protocol::items::TurnItem::AgentMessage(_)
            | codex_protocol::items::TurnItem::Reasoning(_)
            | codex_protocol::items::TurnItem::WebSearch(_)
            | codex_protocol::items::TurnItem::ImageView(_)
            | codex_protocol::items::TurnItem::ImageGeneration(_)
            | codex_protocol::items::TurnItem::FileChange(_)
            | codex_protocol::items::TurnItem::McpToolCall(_)
            | codex_protocol::items::TurnItem::ContextCompaction(_) => false,
        };

        if should_upsert {
            let item = ThreadItemPayload::from(item.clone());
            if is_review_mode_item {
                self.upsert_review_mode_item(Some(turn_id), item);
            } else {
                self.upsert_item_in_turn_id(turn_id, item);
            }
        }
    }

    fn handle_web_search_begin(&mut self, payload: &WebSearchBeginEvent) {
        let item = ThreadItemPayload::WebSearch(WebSearchItem {
            id: payload.call_id.clone(),
            query: String::new(),
            action: None,
            results: None,
        });
        self.upsert_item_in_current_turn(item);
    }

    fn handle_web_search_end(&mut self, payload: &WebSearchEndEvent) {
        let item = ThreadItemPayload::WebSearch(WebSearchItem {
            id: payload.call_id.clone(),
            query: payload.query.clone(),
            action: Some(web_search_action_from_core(payload.action.clone())),
            results: payload.results.clone(),
        });
        self.upsert_item_in_current_turn(item);
    }

    fn handle_exec_command_begin(&mut self, payload: &ExecCommandBeginEvent) {
        let item = build_command_execution_begin_item(payload);
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(Some(&payload.turn_id), item, times);
    }

    fn handle_exec_command_end(&mut self, payload: &ExecCommandEndEvent) {
        let item = build_command_execution_end_item(payload);
        // Command completions can arrive out of order. Unified exec may return
        // while a PTY is still running, then emit ExecCommandEnd later from a
        // background exit watcher when that process finally exits. By then, a
        // newer user turn may already have started. Route by event turn_id so
        // replay preserves the original turn association.
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(Some(&payload.turn_id), item, times);
    }

    fn handle_guardian_assessment(&mut self, payload: &GuardianAssessmentEvent) {
        let status = match payload.status {
            GuardianAssessmentStatus::InProgress => CommandExecutionStatus::InProgress,
            GuardianAssessmentStatus::Denied | GuardianAssessmentStatus::Aborted => {
                CommandExecutionStatus::Declined
            }
            GuardianAssessmentStatus::TimedOut => CommandExecutionStatus::Failed,
            // Approval hands the command back to execution, which supplies its completion time.
            GuardianAssessmentStatus::Approved => return,
        };
        let Some(item) = build_item_from_guardian_event(payload, status) else {
            return;
        };
        self.upsert_item(
            (!payload.turn_id.is_empty()).then_some(payload.turn_id.as_str()),
            item,
            ItemTimes {
                completed_at_ms: payload.completed_at_ms,
                ..ItemTimes::legacy_start(payload.started_at_ms)
            },
        );
    }

    fn handle_apply_patch_approval_request(&mut self, payload: &ApplyPatchApprovalRequestEvent) {
        // An approval can be the first event in the history for this file change.
        self.upsert_item(
            (!payload.turn_id.is_empty()).then_some(payload.turn_id.as_str()),
            build_file_change_approval_request_item(payload),
            ItemTimes {
                started_at_ms: Some(payload.started_at_ms),
                completed_at_ms: None,
            },
        );
    }

    fn handle_patch_apply_begin(&mut self, payload: &PatchApplyBeginEvent) {
        let item = build_file_change_begin_item(payload);
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    fn handle_patch_apply_end(&mut self, payload: &PatchApplyEndEvent) {
        let item = build_file_change_end_item(payload);
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    fn handle_dynamic_tool_call_request(
        &mut self,
        payload: &codex_protocol::dynamic_tools::DynamicToolCallRequest,
    ) {
        let item = ThreadItemPayload::DynamicToolCall {
            id: payload.call_id.clone(),
            namespace: payload.namespace.clone(),
            tool: payload.tool.clone(),
            arguments: payload.arguments.clone(),
            status: DynamicToolCallStatus::InProgress,
            content_items: None,
            success: None,
            duration_ms: None,
        };
        self.upsert_item(
            (!payload.turn_id.is_empty()).then_some(payload.turn_id.as_str()),
            item,
            ItemTimes::legacy_start(payload.started_at_ms),
        );
    }

    fn handle_dynamic_tool_call_response(&mut self, payload: &DynamicToolCallResponseEvent) {
        let status = if payload.success {
            DynamicToolCallStatus::Completed
        } else {
            DynamicToolCallStatus::Failed
        };
        let duration_ms = i64::try_from(payload.duration.as_millis()).ok();
        let item = ThreadItemPayload::DynamicToolCall {
            id: payload.call_id.clone(),
            namespace: payload.namespace.clone(),
            tool: payload.tool.clone(),
            arguments: payload.arguments.clone(),
            status,
            content_items: Some(convert_dynamic_tool_content_items(&payload.content_items)),
            success: Some(payload.success),
            duration_ms,
        };
        self.upsert_item(
            (!payload.turn_id.is_empty()).then_some(payload.turn_id.as_str()),
            item,
            ItemTimes::legacy_completion(payload.completed_at_ms),
        );
    }

    fn handle_mcp_tool_call_begin(&mut self, payload: &McpToolCallBeginEvent) {
        let item = ThreadItemPayload::McpToolCall {
            id: payload.call_id.clone(),
            server: payload.invocation.server.clone(),
            environment_id: payload.invocation.environment_id.clone(),
            tool: payload.invocation.tool.clone(),
            status: McpToolCallStatus::InProgress,
            arguments: payload
                .invocation
                .arguments
                .clone()
                .unwrap_or(serde_json::Value::Null),
            app_context: payload
                .connector_id
                .clone()
                .map(|connector_id| McpToolCallAppContext {
                    connector_id,
                    link_id: payload.link_id.clone(),
                    resource_uri: payload.mcp_app_resource_uri.clone(),
                    app_name: payload.app_name.clone(),
                    action_name: payload.action_name.clone(),
                }),
            mcp_app_resource_uri: payload.mcp_app_resource_uri.clone(),
            mcp_app_ui: payload.mcp_app_ui.clone(),
            plugin_id: payload.plugin_id.clone(),
            read_only_hint: payload.read_only_hint,
            result: None,
            error: None,
            duration_ms: None,
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    fn handle_mcp_tool_call_end(&mut self, payload: &McpToolCallEndEvent) {
        let status = if payload.is_success() {
            McpToolCallStatus::Completed
        } else {
            McpToolCallStatus::Failed
        };
        let duration_ms = i64::try_from(payload.duration.as_millis()).ok();
        let (result, error) = match &payload.result {
            Ok(value) => (
                Some(Box::new(McpToolCallResult {
                    content: value.content.clone(),
                    structured_content: value.structured_content.clone(),
                    meta: value.meta.clone(),
                })),
                None,
            ),
            Err(message) => (
                None,
                Some(McpToolCallError {
                    message: message.clone(),
                }),
            ),
        };
        let item = ThreadItemPayload::McpToolCall {
            id: payload.call_id.clone(),
            server: payload.invocation.server.clone(),
            environment_id: payload.invocation.environment_id.clone(),
            tool: payload.invocation.tool.clone(),
            status,
            arguments: payload
                .invocation
                .arguments
                .clone()
                .unwrap_or(serde_json::Value::Null),
            app_context: payload
                .connector_id
                .clone()
                .map(|connector_id| McpToolCallAppContext {
                    connector_id,
                    link_id: payload.link_id.clone(),
                    resource_uri: payload.mcp_app_resource_uri.clone(),
                    app_name: payload.app_name.clone(),
                    action_name: payload.action_name.clone(),
                }),
            mcp_app_resource_uri: payload.mcp_app_resource_uri.clone(),
            mcp_app_ui: payload.mcp_app_ui.clone(),
            plugin_id: payload.plugin_id.clone(),
            read_only_hint: payload.read_only_hint,
            result,
            error,
            duration_ms,
        };
        if payload.turn_id.is_empty() {
            self.upsert_item_in_current_turn(item);
        } else {
            self.upsert_item_in_turn_id(&payload.turn_id, item);
        }
    }

    fn handle_view_image_tool_call(&mut self, payload: &ViewImageToolCallEvent) {
        let item = ThreadItemPayload::ImageView {
            id: payload.call_id.clone(),
            path: payload.path.clone().into(),
        };
        self.upsert_item_in_current_turn(item);
    }

    fn handle_image_generation_begin(&mut self, payload: &ImageGenerationBeginEvent) {
        let item = ThreadItemPayload::ImageGeneration(ImageGenerationItem {
            id: payload.call_id.clone(),
            status: String::new(),
            revised_prompt: None,
            image: GeneratedImageRef::Inline {
                result: String::new(),
            },
            transparent_background: None,
            failure: None,
            saved_path: None,
            input_images: Vec::new(),
            imagegen_request_id: None,
            generation_id: None,
            image_metadata: Default::default(),
        });
        self.upsert_item_in_current_turn(item);
    }

    fn handle_image_generation_end(&mut self, payload: &ImageGenerationEndEvent) {
        let item = ThreadItemPayload::ImageGeneration(ImageGenerationItem {
            id: payload.call_id.clone(),
            status: payload.status.clone(),
            revised_prompt: payload.revised_prompt.clone(),
            image: payload.image.clone(),
            transparent_background: payload.transparent_background,
            failure: payload.failure.clone(),
            saved_path: payload.saved_path.clone(),
            input_images: payload.input_images.clone(),
            imagegen_request_id: None,
            generation_id: payload.generation_id.clone(),
            image_metadata: payload.image_metadata.clone(),
        });
        self.upsert_item_in_current_turn(item);
    }

    fn handle_collab_agent_spawn_begin(
        &mut self,
        payload: &codex_protocol::protocol::CollabAgentSpawnBeginEvent,
    ) {
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::SpawnAgent,
            status: CollabAgentToolCallStatus::InProgress,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: Vec::new(),
            prompt: Some(payload.prompt.clone()),
            model: Some(payload.model.clone()),
            reasoning_effort: Some(payload.reasoning_effort.clone()),
            agents_states: HashMap::new(),
        };
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_agent_spawn_end(
        &mut self,
        payload: &codex_protocol::protocol::CollabAgentSpawnEndEvent,
    ) {
        let has_receiver = payload.new_thread_id.is_some();
        let status = match &payload.status {
            AgentStatus::Errored(_) | AgentStatus::NotFound => CollabAgentToolCallStatus::Failed,
            _ if has_receiver => CollabAgentToolCallStatus::Completed,
            _ => CollabAgentToolCallStatus::Failed,
        };
        let (receiver_thread_ids, agents_states) = match &payload.new_thread_id {
            Some(id) => {
                let receiver_id = id.to_string();
                let received_status = CollabAgentState::from(payload.status.clone());
                (
                    vec![receiver_id.clone()],
                    [(receiver_id, received_status)].into_iter().collect(),
                )
            }
            None => (Vec::new(), HashMap::new()),
        };
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::SpawnAgent,
            status,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids,
            prompt: Some(payload.prompt.clone()),
            model: Some(payload.model.clone()),
            reasoning_effort: Some(payload.reasoning_effort.clone()),
            agents_states,
        };
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_agent_interaction_begin(
        &mut self,
        payload: &codex_protocol::protocol::CollabAgentInteractionBeginEvent,
    ) {
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::SendInput,
            status: CollabAgentToolCallStatus::InProgress,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![payload.receiver_thread_id.to_string()],
            prompt: Some(payload.prompt.clone()),
            model: None,
            reasoning_effort: None,
            agents_states: HashMap::new(),
        };
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_agent_interaction_end(
        &mut self,
        payload: &codex_protocol::protocol::CollabAgentInteractionEndEvent,
    ) {
        let status = match &payload.status {
            AgentStatus::Errored(_) | AgentStatus::NotFound => CollabAgentToolCallStatus::Failed,
            _ => CollabAgentToolCallStatus::Completed,
        };
        let receiver_id = payload.receiver_thread_id.to_string();
        let received_status = CollabAgentState::from(payload.status.clone());
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::SendInput,
            status,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![receiver_id.clone()],
            prompt: Some(payload.prompt.clone()),
            model: None,
            reasoning_effort: None,
            agents_states: [(receiver_id, received_status)].into_iter().collect(),
        };
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_sub_agent_activity(
        &mut self,
        payload: &codex_protocol::protocol::SubAgentActivityEvent,
    ) {
        let item = ThreadItemPayload::SubAgentActivity {
            model: payload.model.clone(),
            reasoning_effort: payload.reasoning_effort.clone(),
            id: payload.event_id.clone(),
            kind: payload.kind.into(),
            agent_thread_id: payload.agent_thread_id.to_string(),
            agent_path: String::from(payload.agent_path.clone()),
        };
        let times = ItemTimes::legacy_completion(payload.occurred_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_waiting_begin(
        &mut self,
        payload: &codex_protocol::protocol::CollabWaitingBeginEvent,
    ) {
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::Wait,
            status: CollabAgentToolCallStatus::InProgress,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: payload
                .receiver_thread_ids
                .iter()
                .map(ToString::to_string)
                .collect(),
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states: HashMap::new(),
        };
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_waiting_end(
        &mut self,
        payload: &codex_protocol::protocol::CollabWaitingEndEvent,
    ) {
        // The compatibility event can omit rejected targets from the completed wait.
        if let Some(turn) = &mut self.current_turn
            && let Some(index) = turn.item_index.position(&turn.items, &payload.call_id)
            && matches!(
                &turn.items[index],
                ThreadItemPayload::CollabAgentToolCall {
                    tool: CollabAgentTool::Wait,
                    status: CollabAgentToolCallStatus::Completed
                        | CollabAgentToolCallStatus::Failed,
                    ..
                }
            )
        {
            return;
        }
        let status = if payload
            .statuses
            .values()
            .any(|status| matches!(status, AgentStatus::Errored(_) | AgentStatus::NotFound))
        {
            CollabAgentToolCallStatus::Failed
        } else {
            CollabAgentToolCallStatus::Completed
        };
        let mut receiver_thread_ids: Vec<String> =
            payload.statuses.keys().map(ToString::to_string).collect();
        receiver_thread_ids.sort();
        let agents_states = payload
            .statuses
            .iter()
            .map(|(id, status)| (id.to_string(), CollabAgentState::from(status.clone())))
            .collect();
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::Wait,
            status,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids,
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states,
        };
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_close_begin(
        &mut self,
        payload: &codex_protocol::protocol::CollabCloseBeginEvent,
    ) {
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::CloseAgent,
            status: CollabAgentToolCallStatus::InProgress,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![payload.receiver_thread_id.to_string()],
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states: HashMap::new(),
        };
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_close_end(&mut self, payload: &codex_protocol::protocol::CollabCloseEndEvent) {
        let status = match &payload.status {
            AgentStatus::Errored(_) | AgentStatus::NotFound => CollabAgentToolCallStatus::Failed,
            _ => CollabAgentToolCallStatus::Completed,
        };
        let receiver_id = payload.receiver_thread_id.to_string();
        let agents_states = [(
            receiver_id.clone(),
            CollabAgentState::from(payload.status.clone()),
        )]
        .into_iter()
        .collect();
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::CloseAgent,
            status,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![receiver_id],
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states,
        };
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_resume_begin(
        &mut self,
        payload: &codex_protocol::protocol::CollabResumeBeginEvent,
    ) {
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::ResumeAgent,
            status: CollabAgentToolCallStatus::InProgress,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![payload.receiver_thread_id.to_string()],
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states: HashMap::new(),
        };
        let times = ItemTimes::legacy_start(payload.started_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_collab_resume_end(
        &mut self,
        payload: &codex_protocol::protocol::CollabResumeEndEvent,
    ) {
        let status = match &payload.status {
            AgentStatus::Errored(_) | AgentStatus::NotFound => CollabAgentToolCallStatus::Failed,
            _ => CollabAgentToolCallStatus::Completed,
        };
        let receiver_id = payload.receiver_thread_id.to_string();
        let agents_states = [(
            receiver_id.clone(),
            CollabAgentState::from(payload.status.clone()),
        )]
        .into_iter()
        .collect();
        let item = ThreadItemPayload::CollabAgentToolCall {
            id: payload.call_id.clone(),
            tool: CollabAgentTool::ResumeAgent,
            status,
            sender_thread_id: payload.sender_thread_id.to_string(),
            receiver_thread_ids: vec![receiver_id],
            prompt: None,
            model: None,
            reasoning_effort: None,
            agents_states,
        };
        let times = ItemTimes::legacy_completion(payload.completed_at_ms);
        self.upsert_item(/*turn_id*/ None, item, times);
    }

    fn handle_context_compacted(&mut self, _payload: &ContextCompactedEvent) {
        let id = self.next_item_id();
        self.push_item_in_current_turn(ThreadItemPayload::ContextCompaction { id });
    }

    fn handle_entered_review_mode(
        &mut self,
        payload: &codex_protocol::protocol::EnteredReviewModeEvent,
    ) {
        let review = payload
            .user_facing_hint
            .clone()
            .unwrap_or_else(|| "Review requested.".to_string());
        let id = payload
            .item_id
            .clone()
            .unwrap_or_else(|| self.next_item_id());
        self.upsert_review_mode_item(
            payload.turn_id.as_deref(),
            ThreadItemPayload::EnteredReviewMode { id, review },
        );
    }

    fn handle_exited_review_mode(
        &mut self,
        payload: &codex_protocol::protocol::ExitedReviewModeEvent,
    ) {
        let review = review_output_text(payload.review_output.as_ref());
        let id = payload
            .item_id
            .clone()
            .unwrap_or_else(|| self.next_item_id());
        self.upsert_review_mode_item(
            payload.turn_id.as_deref(),
            ThreadItemPayload::ExitedReviewMode { id, review },
        );
    }

    fn upsert_review_mode_item(&mut self, turn_id: Option<&str>, item: ThreadItemPayload) {
        let Some(turn_id) = turn_id else {
            self.upsert_item_in_current_turn(item);
            return;
        };
        let current_turn_matches = self
            .current_turn
            .as_ref()
            .is_some_and(|turn| turn.id == turn_id);
        if !current_turn_matches && !self.turns.iter().any(|turn| turn.id == turn_id) {
            self.finish_current_turn();
            let turn = self.new_turn(Some(turn_id.to_string()));
            self.record_changed_pending_turn(&turn);
            self.current_turn = Some(turn);
        }
        self.upsert_item_in_turn_id(turn_id, item);
    }

    fn handle_error(&mut self, payload: &ErrorEvent) {
        if !payload.affects_turn_status() {
            return;
        }
        let tracking_changes = self.is_tracking_changes();
        let changed_turn = if let Some(turn) = self.current_turn.as_mut() {
            turn.status = TurnStatus::Failed;
            turn.error = Some(V2TurnError::from(payload.clone()));
            tracking_changes.then(|| ThreadHistoryTurnMetadata::from_pending_turn(turn))
        } else {
            None
        };
        if let Some(changed_turn) = changed_turn {
            self.record_changed_turn(changed_turn);
        }
    }

    fn handle_turn_aborted(&mut self, payload: &TurnAbortedEvent) {
        let terminal_error = payload.error.clone().map(V2TurnError::from);
        let apply_abort = |turn: &mut PendingTurn| {
            turn.status = TurnStatus::Interrupted;
            if let Some(error) = terminal_error.as_ref() {
                turn.error = Some(error.clone());
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            ThreadHistoryTurnMetadata::from_pending_turn(turn)
        };
        if let Some(turn_id) = payload.turn_id.as_deref() {
            // Prefer an exact ID match so we interrupt the turn explicitly targeted by the event.
            if let Some(turn) = self.current_turn.as_mut().filter(|turn| turn.id == turn_id) {
                let changed_turn = apply_abort(turn);
                self.record_changed_turn(changed_turn);
                self.finish_current_turn();
                return;
            }

            if let Some(turn) = self.turns.iter_mut().find(|turn| turn.id == turn_id) {
                let changed_turn = apply_abort(turn);
                self.record_changed_turn(changed_turn);
                return;
            }
        }

        // Fall back only when the abort or the active turn lacks an explicit ID.
        if let Some(turn) = self.current_turn.as_mut()
            && (payload.turn_id.is_none() || turn.has_generated_id)
        {
            let changed_turn = apply_abort(turn);
            self.record_changed_turn(changed_turn);
            self.finish_current_turn();
        }
    }

    fn handle_turn_started(&mut self, payload: &TurnStartedEvent) {
        self.finish_current_turn();
        let mut turn = self
            .new_turn(Some(payload.turn_id.clone()))
            .with_status(TurnStatus::InProgress)
            .with_started_at(payload.started_at)
            .opened_explicitly();
        turn.root_turn_id = payload.root_turn_id.clone();
        self.record_changed_pending_turn(&turn);
        self.current_turn = Some(turn);
    }

    fn handle_turn_complete(&mut self, payload: &TurnCompleteEvent) {
        let terminal_error = payload.error.clone().map(V2TurnError::from);
        let apply_completion = |turn: &mut PendingTurn| {
            if let Some(error) = terminal_error.as_ref() {
                turn.status = TurnStatus::Failed;
                turn.error = Some(error.clone());
            } else if matches!(turn.status, TurnStatus::Completed | TurnStatus::InProgress) {
                turn.status = TurnStatus::Completed;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            ThreadHistoryTurnMetadata::from_pending_turn(turn)
        };

        // Prefer an exact ID match from the active turn and then close it.
        if let Some(current_turn) = self
            .current_turn
            .as_mut()
            .filter(|turn| turn.id == payload.turn_id)
        {
            let changed_turn = apply_completion(current_turn);
            self.record_changed_turn(changed_turn);
            self.finish_current_turn();
            return;
        }

        if let Some(turn) = self
            .turns
            .iter_mut()
            .find(|turn| turn.id == payload.turn_id)
        {
            if let Some(error) = terminal_error.as_ref() {
                turn.status = TurnStatus::Failed;
                turn.error = Some(error.clone());
            } else if matches!(turn.status, TurnStatus::Completed | TurnStatus::InProgress) {
                turn.status = TurnStatus::Completed;
            }
            turn.completed_at = payload.completed_at;
            turn.duration_ms = payload.duration_ms;
            let changed_turn = ThreadHistoryTurnMetadata::from_pending_turn(turn);
            self.record_changed_turn(changed_turn);
            return;
        }

        // If the completion event cannot be matched, apply it to the active turn.
        if let Some(current_turn) = self.current_turn.as_mut() {
            let changed_turn = apply_completion(current_turn);
            self.record_changed_turn(changed_turn);
            self.finish_current_turn();
        }
    }

    /// Marks the current turn as containing a persisted compaction marker.
    ///
    /// This keeps compaction-only legacy turns from being dropped by
    /// `finish_current_turn` when they have no renderable items and were not
    /// explicitly opened.
    fn handle_compacted(&mut self, _payload: &CompactedItem) {
        self.ensure_turn().saw_compaction = true;
    }

    fn handle_thread_rollback(&mut self, payload: &ThreadRolledBackEvent) {
        self.finish_current_turn();

        let n = usize::try_from(payload.num_turns).unwrap_or(usize::MAX);
        let removed_turn_ids = if n >= self.turns.len() {
            self.turns.iter().map(|turn| turn.id.clone()).collect()
        } else if n == 0 {
            Vec::new()
        } else {
            self.turns[self.turns.len() - n..]
                .iter()
                .map(|turn| turn.id.clone())
                .collect()
        };
        self.record_removed_turn_ids(removed_turn_ids);

        if n >= self.turns.len() {
            self.turns.clear();
        } else {
            self.turns.truncate(self.turns.len().saturating_sub(n));
        }

        let item_count: usize = self.turns.iter().map(|t| t.items.len()).sum();
        self.next_item_index = i64::try_from(item_count.saturating_add(1)).unwrap_or(i64::MAX);
    }

    fn finish_current_turn(&mut self) {
        if let Some(turn) = self.current_turn.take() {
            if turn.items.is_empty() && !turn.opened_explicitly && !turn.saw_compaction {
                return;
            }
            self.turns.push(turn);
        }
    }

    fn new_turn(&mut self, id: Option<String>) -> PendingTurn {
        let has_generated_id = id.is_none();
        let id = id.unwrap_or_else(|| {
            if self.next_rollout_index == 0 {
                Uuid::now_v7().to_string()
            } else {
                format!("rollout-{}", self.current_rollout_index)
            }
        });
        PendingTurn {
            id,
            has_generated_id,
            root_turn_id: None,
            items: Vec::new(),
            item_index: TurnItemIndex::default(),
            evictable_agent_item: None,
            item_times: HashMap::new(),
            error: None,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            opened_explicitly: false,
            saw_compaction: false,
            rollout_start_index: self.current_rollout_index,
        }
    }

    fn ensure_turn(&mut self) -> &mut PendingTurn {
        if self.current_turn.is_none() {
            let turn = self.new_turn(/*id*/ None);
            self.record_changed_pending_turn(&turn);
            self.current_turn = Some(turn);
        }

        if let Some(turn) = self.current_turn.as_mut() {
            return turn;
        }

        unreachable!("current turn must exist after initialization");
    }

    fn push_item_in_current_turn(&mut self, item: ThreadItemPayload) {
        let tracking_changes = self.is_tracking_changes();
        let changed_item = {
            let turn = self.ensure_turn();
            let changed_item = tracking_changes.then(|| (turn.id.clone(), item.clone()));
            turn.item_index.push(&mut turn.items, item);
            changed_item
        };
        if let Some((turn_id, item)) = changed_item {
            self.record_changed_item(turn_id, item);
        }
    }

    fn turn_mut(&mut self, turn_id: &str) -> Option<&mut PendingTurn> {
        self.current_turn
            .as_mut()
            .filter(|turn| turn.id == turn_id)
            .or_else(|| self.turns.iter_mut().find(|turn| turn.id == turn_id))
    }

    fn upsert_item_in_turn_id(&mut self, turn_id: &str, item: ThreadItemPayload) {
        self.upsert_item(Some(turn_id), item, ItemTimes::default());
    }

    fn upsert_item_in_current_turn(&mut self, item: ThreadItemPayload) {
        self.upsert_item(/*turn_id*/ None, item, ItemTimes::default());
    }

    fn upsert_item(&mut self, turn_id: Option<&str>, item: ThreadItemPayload, times: ItemTimes) {
        let tracking_changes = self.is_tracking_changes();
        let turn = if let Some(turn_id) = turn_id {
            let Some(turn) = self.turn_mut(turn_id) else {
                warn!(
                    item_id = item.id(),
                    "dropping turn-scoped item for unknown turn id `{turn_id}`"
                );
                return;
            };
            turn
        } else {
            self.ensure_turn()
        };
        turn.record_item_times(item.id(), times);
        let item = turn.item_index.upsert(&mut turn.items, item);
        if tracking_changes {
            let turn_id = turn.id.clone();
            let item = item.clone();
            self.record_changed_item(turn_id, item);
        }
    }

    fn is_tracking_changes(&self) -> bool {
        self.active_change_set.is_some()
    }

    fn record_changed_item(&mut self, turn_id: String, item: ThreadItemPayload) {
        if let Some(change_set) = self.active_change_set.as_mut() {
            change_set.changed_items.push(ThreadHistoryItemChange {
                turn_id,
                item: ThreadItem::untimed(item),
            });
        }
    }

    fn record_changed_pending_turn(&mut self, turn: &PendingTurn) {
        if self.is_tracking_changes() {
            self.record_changed_turn(ThreadHistoryTurnMetadata::from_pending_turn(turn));
        }
    }

    fn record_changed_turn(&mut self, turn: ThreadHistoryTurnMetadata) {
        if let Some(change_set) = self.active_change_set.as_mut() {
            change_set.changed_turns.push(turn);
        }
    }

    fn record_removed_turn_ids(&mut self, removed_turn_ids: Vec<String>) {
        if let Some(change_set) = self.active_change_set.as_mut() {
            change_set.removed_turn_ids.extend(removed_turn_ids);
        }
    }

    fn next_item_id(&mut self) -> String {
        let id = format!("item-{}", self.next_item_index);
        self.next_item_index += 1;
        id
    }

    fn build_user_inputs(&self, payload: &UserMessageEvent) -> Vec<UserInput> {
        let mut content = Vec::new();
        if !payload.message.trim().is_empty() {
            content.push(UserInput::Text {
                text: payload.message.clone(),
                text_elements: payload
                    .text_elements
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect(),
            });
        }
        let has_complete_image_order = payload.has_complete_image_order();
        if has_complete_image_order {
            let mut inline_index = 0;
            let mut file_index = 0;
            for image_kind in &payload.image_order {
                let (image, detail) = match image_kind {
                    UserMessageImageKind::Inline => {
                        let Some(image) = payload
                            .images
                            .as_deref()
                            .and_then(|images| images.get(inline_index))
                        else {
                            continue;
                        };
                        let detail = payload.image_details.get(inline_index).copied().flatten();
                        inline_index += 1;
                        (ImageReference::Inline { url: image.clone() }, detail)
                    }
                    UserMessageImageKind::File => {
                        let Some(file_id) = payload
                            .file_ids
                            .as_deref()
                            .and_then(|file_ids| file_ids.get(file_index))
                        else {
                            continue;
                        };
                        let detail = payload.file_id_details.get(file_index).copied().flatten();
                        file_index += 1;
                        (
                            ImageReference::File {
                                file_id: file_id.clone(),
                            },
                            detail,
                        )
                    }
                };
                content.push(UserInput::Image { image, detail });
            }
        } else if let Some(images) = &payload.images {
            for (idx, image) in images.iter().enumerate() {
                content.push(UserInput::Image {
                    image: ImageReference::Inline { url: image.clone() },
                    detail: payload.image_details.get(idx).copied().flatten(),
                });
            }
        }
        if !has_complete_image_order && let Some(file_ids) = &payload.file_ids {
            for (idx, file_id) in file_ids.iter().enumerate() {
                content.push(UserInput::Image {
                    image: ImageReference::File {
                        file_id: file_id.clone(),
                    },
                    detail: payload.file_id_details.get(idx).copied().flatten(),
                });
            }
        }
        for (idx, path) in payload.local_images.iter().enumerate() {
            content.push(UserInput::LocalImage {
                path: path.clone(),
                detail: payload.local_image_details.get(idx).copied().flatten(),
            });
        }
        if payload.has_complete_audio_order() {
            let mut inline_index = 0;
            let mut file_index = 0;
            for audio_kind in &payload.audio_order {
                let audio = match audio_kind {
                    UserMessageAudioKind::Inline => {
                        let Some(url) = payload
                            .audio
                            .as_deref()
                            .and_then(|audio| audio.get(inline_index))
                        else {
                            continue;
                        };
                        inline_index += 1;
                        codex_protocol::models::AudioReference::Inline {
                            audio_url: url.clone(),
                        }
                    }
                    UserMessageAudioKind::File => {
                        let Some(audio) = payload
                            .audio_references
                            .as_deref()
                            .and_then(|audio| audio.get(file_index))
                        else {
                            continue;
                        };
                        file_index += 1;
                        audio.clone()
                    }
                };
                content.push(UserInput::from(
                    codex_protocol::user_input::UserInput::Audio { audio },
                ));
            }
        } else if let Some(audio) = &payload.audio_references {
            content.extend(audio.iter().cloned().map(|audio| {
                UserInput::from(codex_protocol::user_input::UserInput::Audio { audio })
            }));
        } else if let Some(audio) = &payload.audio {
            content.extend(audio.iter().cloned().map(|url| UserInput::Audio {
                audio: crate::AudioReference::Inline { url },
            }));
        }
        content.extend(
            payload
                .local_audio
                .iter()
                .cloned()
                .map(|path| UserInput::LocalAudio { path }),
        );
        content
    }
}

/// These items get synthetic IDs when reconstructed from compatibility events.
fn has_idless_legacy_copy(item: &codex_protocol::items::TurnItem) -> bool {
    use codex_protocol::items::TurnItem;
    matches!(
        item,
        TurnItem::UserMessage(_)
            | TurnItem::AgentMessage(_)
            | TurnItem::Reasoning(_)
            | TurnItem::ContextCompaction(_)
    )
}

fn convert_dynamic_tool_content_items(
    items: &[codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem],
) -> Vec<DynamicToolCallOutputContentItem> {
    items
        .iter()
        .cloned()
        .map(|item| match item {
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputText { text } => {
                DynamicToolCallOutputContentItem::InputText { text }
            }
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputImage {
                image_url,
            } => DynamicToolCallOutputContentItem::InputImage { image_url },
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputAudio {
                audio_url,
            } => DynamicToolCallOutputContentItem::InputAudio { audio_url },
        })
        .collect()
}

const TURN_ITEM_INDEX_THRESHOLD: usize = 32;

/// Lazily indexes a turn's append-only item list. Replacements keep the same ID
/// and position; duplicate IDs continue to resolve to their first occurrence.
/// Keep this index with its turn, including after completion and across rollback.
#[derive(Default)]
struct TurnItemIndex {
    positions: Option<HashMap<String, usize>>,
}

impl TurnItemIndex {
    fn push(&mut self, items: &mut Vec<ThreadItemPayload>, item: ThreadItemPayload) {
        if let Some(positions) = &mut self.positions {
            positions
                .entry(item.id().to_string())
                .or_insert(items.len());
        }
        items.push(item);
    }

    fn position(&mut self, items: &[ThreadItemPayload], id: &str) -> Option<usize> {
        if self.positions.is_none() && items.len() >= TURN_ITEM_INDEX_THRESHOLD {
            let mut positions = HashMap::with_capacity(items.len());
            for (index, existing) in items.iter().enumerate() {
                positions.entry(existing.id().to_string()).or_insert(index);
            }
            self.positions = Some(positions);
        }

        match &self.positions {
            Some(positions) => positions.get(id).copied(),
            None => items.iter().position(|existing| existing.id() == id),
        }
    }

    fn upsert<'a>(
        &mut self,
        items: &'a mut Vec<ThreadItemPayload>,
        item: ThreadItemPayload,
    ) -> &'a ThreadItemPayload {
        if let Some(index) = self.position(items, item.id()) {
            items[index] = item;
            &items[index]
        } else {
            let index = items.len();
            self.push(items, item);
            &items[index]
        }
    }
}

struct PendingTurn {
    id: String,
    has_generated_id: bool,
    root_turn_id: Option<String>,
    items: Vec<ThreadItemPayload>,
    item_index: TurnItemIndex,
    evictable_agent_item: Option<usize>,
    item_times: HashMap<String, ItemTimes>,
    error: Option<TurnError>,
    status: TurnStatus,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    /// True when this turn originated from an explicit `turn_started`/`turn_complete`
    /// boundary, so we preserve it even if it has no renderable items.
    opened_explicitly: bool,
    /// True when this turn includes a persisted `RolloutItem::Compacted`, which
    /// should keep the turn from being dropped even without normal items.
    saw_compaction: bool,
    /// Index of the rollout item that opened this turn during replay.
    rollout_start_index: usize,
}

impl PendingTurn {
    fn record_item_times(&mut self, item_id: &str, times: ItemTimes) {
        if times.started_at_ms.is_some() || times.completed_at_ms.is_some() {
            let recorded = self.item_times.entry(item_id.to_owned()).or_default();
            // Canonical and compatibility events can describe the same item.
            // Each fills in only the part of its lifecycle we have yet to observe.
            recorded.started_at_ms = recorded.started_at_ms.or(times.started_at_ms);
            recorded.completed_at_ms = recorded.completed_at_ms.or(times.completed_at_ms);
        }
    }

    fn opened_explicitly(mut self) -> Self {
        self.opened_explicitly = true;
        self
    }

    fn with_status(mut self, status: TurnStatus) -> Self {
        self.status = status;
        self
    }

    fn with_started_at(mut self, started_at: Option<i64>) -> Self {
        self.started_at = started_at;
        self
    }

    fn snapshot(&self, items_view: TurnItemsView) -> Turn {
        let items = items_view.project_items(&self.items);
        Turn {
            id: self.id.clone(),
            root_turn_id: self.root_turn_id.clone(),
            items: history_items_with_times(items, &self.item_times),
            items_view,
            error: self.error.clone(),
            status: self.status.clone(),
            started_at: self.started_at,
            completed_at: self.completed_at,
            duration_ms: self.duration_ms,
        }
    }
}

impl From<PendingTurn> for Turn {
    fn from(value: PendingTurn) -> Self {
        Self {
            id: value.id,
            root_turn_id: value.root_turn_id,
            items: history_items_with_times(value.items, &value.item_times),
            items_view: TurnItemsView::Full,
            error: value.error,
            status: value.status,
            started_at: value.started_at,
            completed_at: value.completed_at,
            duration_ms: value.duration_ms,
        }
    }
}

impl From<&PendingTurn> for Turn {
    fn from(value: &PendingTurn) -> Self {
        value.snapshot(TurnItemsView::Full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::v2::AgentMessageDelivery;
    use crate::protocol::v2::AsyncUserInputQuestion;
    use crate::protocol::v2::CommandExecutionSource;
    use codex_extension_items::ExtensionItem as CoreExtensionItem;
    use codex_extension_items::sleep::SleepItem as CoreSleepItem;
    use codex_protocol::ThreadId;
    use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem as CoreDynamicToolCallOutputContentItem;
    use codex_protocol::items::CommandExecutionItem as CoreCommandExecutionItem;
    use codex_protocol::items::CommandExecutionStatus as CoreCommandExecutionStatus;
    use codex_protocol::items::EnteredReviewModeItem as CoreEnteredReviewModeItem;
    use codex_protocol::items::ExitedReviewModeItem as CoreExitedReviewModeItem;
    use codex_protocol::items::HookPromptFragment as CoreHookPromptFragment;
    use codex_protocol::items::SubAgentActivityItem as CoreSubAgentActivityItem;
    use codex_protocol::items::TurnItem as CoreTurnItem;
    use codex_protocol::items::UserMessageItem as CoreUserMessageItem;
    use codex_protocol::items::build_hook_prompt_message;
    use codex_protocol::mcp::CallToolResult;
    use codex_protocol::models::AudioReference as CoreAudioReference;
    use codex_protocol::models::ImageDetail;
    use codex_protocol::models::MessagePhase as CoreMessagePhase;
    use codex_protocol::models::WebSearchAction as CoreWebSearchAction;
    use codex_protocol::parse_command::ParsedCommand;
    use codex_protocol::protocol::AgentReasoningEvent;
    use codex_protocol::protocol::AgentReasoningRawContentEvent;
    use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
    use codex_protocol::protocol::CodexErrorInfo;
    use codex_protocol::protocol::DynamicToolCallResponseEvent;
    use codex_protocol::protocol::EnteredReviewModeEvent;
    use codex_protocol::protocol::ExecCommandBeginEvent;
    use codex_protocol::protocol::ExecCommandEndEvent;
    use codex_protocol::protocol::ExecCommandSource;
    use codex_protocol::protocol::ExitedReviewModeEvent;
    use codex_protocol::protocol::ItemStartedEvent;
    use codex_protocol::protocol::McpInvocation;
    use codex_protocol::protocol::McpToolCallEndEvent;
    use codex_protocol::protocol::PatchApplyBeginEvent;
    use codex_protocol::protocol::ReviewTarget;
    use codex_protocol::protocol::SubAgentActivityKind as CoreSubAgentActivityKind;
    use codex_protocol::protocol::ThreadRolledBackEvent;
    use codex_protocol::protocol::TurnAbortReason;
    use codex_protocol::protocol::TurnAbortedEvent;
    use codex_protocol::protocol::TurnCompleteEvent;
    use codex_protocol::protocol::TurnStartedEvent;
    use codex_protocol::protocol::UserMessageEvent;
    use codex_protocol::protocol::WebSearchBeginEvent;
    use codex_protocol::protocol::WebSearchEndEvent;
    use codex_protocol::user_input::UserInput as CoreUserInput;
    use codex_rollout::CompactedItem;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;
    use std::time::Duration;
    use uuid::Uuid;

    fn indexed_sleep_item(id: &str, duration_ms: u64) -> ThreadItemPayload {
        ThreadItemPayload::Sleep(CoreSleepItem {
            id: id.to_string(),
            duration_ms,
        })
    }

    #[test]
    fn pushed_duplicates_resolve_to_first_occurrence_before_and_after_indexing() {
        for count in [2, TURN_ITEM_INDEX_THRESHOLD, TURN_ITEM_INDEX_THRESHOLD * 2] {
            let mut index = TurnItemIndex::default();
            let mut items = Vec::new();
            let original = indexed_sleep_item("duplicate", /*duration_ms*/ 1);
            for _ in 0..count {
                index.push(&mut items, original.clone());
            }
            let updated = indexed_sleep_item("duplicate", /*duration_ms*/ 2);
            index.upsert(&mut items, updated.clone());
            // Appends after index activation must also keep the first position.
            index.push(&mut items, original.clone());
            index.upsert(&mut items, updated.clone());
            let appended = indexed_sleep_item("appended", /*duration_ms*/ 3);
            index.push(
                &mut items,
                indexed_sleep_item("appended", /*duration_ms*/ 1),
            );
            index.upsert(&mut items, appended.clone());

            let mut expected = vec![original; count + 1];
            expected[0] = updated;
            expected.push(appended);
            assert_eq!(items, expected);
        }
    }

    #[test]
    fn paginated_snapshot_keeps_reasoning_and_compaction_lifecycle() {
        use codex_protocol::items::ContextCompactionItem;
        use codex_protocol::items::ReasoningItem;
        use codex_protocol::protocol::HasLegacyEvent;

        let mode = ThreadHistoryMode::Paginated;
        let mut builder = ThreadHistoryBuilder::new();
        let turn_id = "turn-1".to_string();
        builder.handle_event_for_history_mode(
            &EventMsg::TurnStarted(TurnStartedEvent {
                turn_id: turn_id.clone(),
                turn_attribution: None,
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            mode,
        );
        let mut expected = Vec::new();
        for item in [
            CoreTurnItem::Reasoning(ReasoningItem {
                id: "reasoning".into(),
                summary_text: vec!["summary".into()],
                raw_content: vec!["content".into()],
            }),
            CoreTurnItem::ContextCompaction(ContextCompactionItem {
                id: "compaction".into(),
            }),
        ] {
            let started = ItemStartedEvent {
                thread_id: ThreadId::default(),
                turn_id: turn_id.clone(),
                item: item.clone(),
                started_at_ms: 10,
            };
            builder.handle_event_for_history_mode(&EventMsg::ItemStarted(started), mode);
            let completed = ItemCompletedEvent {
                content_token_count: None,
                thread_id: ThreadId::default(),
                turn_id: turn_id.clone(),
                item,
                started_at_ms: Some(10),
                completed_at_ms: 20,
            };
            expected.push(ThreadItem::from(&completed));
            let copies = completed.as_legacy_events(/*show_raw_agent_reasoning*/ true);
            builder.handle_event_for_history_mode(&EventMsg::ItemCompleted(completed), mode);
            for copy in copies {
                builder.handle_event_for_history_mode(&copy, mode);
            }
        }
        assert_eq!(builder.active_turn_snapshot().unwrap().items, expected);
    }

    #[test]
    fn builds_multiple_turns_with_reasoning_items() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "First turn".into(),
                images: Some(vec!["https://example.com/one.png".into()]),
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "Hi there".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::AgentReasoning(AgentReasoningEvent {
                text: "thinking".into(),
            }),
            EventMsg::AgentReasoningRawContent(AgentReasoningRawContentEvent {
                text: "full reasoning".into(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Second turn".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "Reply two".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
        ];

        let mut builder = ThreadHistoryBuilder::new();
        for event in &events {
            builder.handle_event(event);
        }
        let turns = builder.finish();
        assert_eq!(turns.len(), 2);

        let first = &turns[0];
        assert!(Uuid::parse_str(&first.id).is_ok());
        assert_eq!(first.status, TurnStatus::Completed);
        assert_eq!(first.items.len(), 3);
        assert_eq!(
            first.items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: None,
                content: vec![
                    UserInput::Text {
                        text: "First turn".into(),
                        text_elements: Vec::new(),
                    },
                    UserInput::Image {
                        image: ImageReference::Inline {
                            url: "https://example.com/one.png".into(),
                        },
                        detail: None,
                    }
                ],
            }
        );
        assert_eq!(
            first.items[1].payload,
            ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "item-2".into(),
                text: "Hi there".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }
        );
        assert_eq!(
            first.items[2].payload,
            ThreadItemPayload::Reasoning {
                id: "item-3".into(),
                summary: vec!["thinking".into()],
                content: vec!["full reasoning".into()],
            }
        );

        let second = &turns[1];
        assert!(Uuid::parse_str(&second.id).is_ok());
        assert_ne!(first.id, second.id);
        assert_eq!(second.items.len(), 2);
        assert_eq!(
            second.items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-4".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "Second turn".into(),
                    text_elements: Vec::new(),
                }],
            }
        );
        assert_eq!(
            second.items[1].payload,
            ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "item-5".into(),
                text: "Reply two".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }
        );
    }

    #[test]
    fn review_mode_events_replay_persisted_ids() {
        let events = vec![
            EventMsg::EnteredReviewMode(EnteredReviewModeEvent {
                target: ReviewTarget::Custom {
                    instructions: "review this".into(),
                },
                user_facing_hint: Some("Review requested.".into()),
                turn_id: Some("turn-1".into()),
                item_id: Some("entered-review".into()),
            }),
            EventMsg::ExitedReviewMode(ExitedReviewModeEvent {
                turn_id: Some("turn-1".into()),
                item_id: Some("exited-review".into()),
                review_output: None,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-1".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let mut builder = ThreadHistoryBuilder::new();
        for event in &events {
            builder.handle_event(event);
        }
        let turns = builder.finish();

        assert_eq!(turns[0].id, "turn-1");
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::EnteredReviewMode {
                    id: "entered-review".into(),
                    review: "Review requested.".into(),
                },
                &ThreadItemPayload::ExitedReviewMode {
                    id: "exited-review".into(),
                    review: REVIEW_FALLBACK_MESSAGE.into(),
                },
            ]
        );
    }

    #[test]
    fn review_mode_items_replay_without_turn_started() {
        let thread_id = ThreadId::new();
        let entered = CoreTurnItem::EnteredReviewMode(CoreEnteredReviewModeItem {
            id: "entered-review".into(),
            target: ReviewTarget::Custom {
                instructions: "review this".into(),
            },
            user_facing_hint: "Review requested.".into(),
        });
        let exited = CoreTurnItem::ExitedReviewMode(CoreExitedReviewModeItem {
            id: "exited-review".into(),
            review_output: None,
        });
        let events = vec![
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: "turn-1".into(),
                item: entered,
                started_at_ms: Some(0),
                completed_at_ms: 0,
            }),
            // A late abort for a discarded turn must preserve the review turn's explicit ID.
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some("discarded-turn".into()),
                started_at: None,
                reason: TurnAbortReason::Replaced,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: "turn-1".into(),
                item: exited,
                started_at_ms: Some(0),
                completed_at_ms: 0,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-1".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let mut builder = ThreadHistoryBuilder::new();
        for event in &events {
            builder.handle_event(event);
        }
        let turns = builder.finish();

        assert_eq!(turns[0].id, "turn-1");
        assert_eq!(turns[0].status, TurnStatus::Completed);
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::EnteredReviewMode {
                    id: "entered-review".into(),
                    review: "Review requested.".into(),
                },
                &ThreadItemPayload::ExitedReviewMode {
                    id: "exited-review".into(),
                    review: REVIEW_FALLBACK_MESSAGE.into(),
                },
            ]
        );
    }

    #[test]
    fn rebuilds_user_message_attachments_from_legacy_events() {
        let local_image_path = PathBuf::from("/tmp/local.png");
        let local_audio_path = PathBuf::from("/tmp/local.wav");
        let events = vec![RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                client_id: None,
                message: "inspect these".into(),
                images: Some(vec!["https://example.com/image.png".into()]),
                image_details: vec![Some(ImageDetail::Original)],
                file_ids: Some(vec!["file_123".into()]),
                file_id_details: vec![Some(ImageDetail::High)],
                image_order: vec![UserMessageImageKind::File, UserMessageImageKind::Inline],
                local_images: vec![local_image_path.clone()],
                local_image_details: vec![Some(ImageDetail::Original)],
                audio: Some(vec!["https://example.com/audio.mp3".into()]),
                audio_references: None,
                audio_order: Vec::new(),
                local_audio: vec![local_audio_path.clone()],
                text_elements: Vec::new(),
            },
        ))];

        let turns = build_turns_from_rollout_items(&events);

        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: None,
                content: vec![
                    UserInput::Text {
                        text: "inspect these".into(),
                        text_elements: Vec::new(),
                    },
                    UserInput::Image {
                        image: ImageReference::File {
                            file_id: "file_123".into(),
                        },
                        detail: Some(ImageDetail::High),
                    },
                    UserInput::Image {
                        image: ImageReference::Inline {
                            url: "https://example.com/image.png".into(),
                        },
                        detail: Some(ImageDetail::Original),
                    },
                    UserInput::LocalImage {
                        path: local_image_path,
                        detail: Some(ImageDetail::Original),
                    },
                    UserInput::Audio {
                        audio: crate::AudioReference::Inline {
                            url: "https://example.com/audio.mp3".into()
                        }
                    },
                    UserInput::LocalAudio {
                        path: local_audio_path,
                    },
                ],
            }
        );
    }

    /// Incomplete ordering metadata must not drop references from the legacy split arrays.
    #[test]
    fn incomplete_image_order_falls_back_to_legacy_order() {
        let events = vec![RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                images: Some(vec!["https://example.com/image.png".into()]),
                file_ids: Some(vec!["file_123".into()]),
                image_order: vec![UserMessageImageKind::File],
                ..Default::default()
            },
        ))];

        let turns = build_turns_from_rollout_items(&events);

        assert_eq!(
            turns[0].items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: None,
                content: vec![
                    UserInput::Image {
                        image: ImageReference::Inline {
                            url: "https://example.com/image.png".into(),
                        },
                        detail: None,
                    },
                    UserInput::Image {
                        image: ImageReference::File {
                            file_id: "file_123".into(),
                        },
                        detail: None,
                    },
                ],
            }
        );
    }

    #[test]
    fn rebuilds_uploaded_and_inline_audio_in_order_from_legacy_events() {
        let item = CoreUserMessageItem::new(&[
            CoreUserInput::Audio {
                audio: CoreAudioReference::File {
                    file_id: "file_audio".into(),
                },
            },
            CoreUserInput::Audio {
                audio: CoreAudioReference::Inline {
                    audio_url: "data:audio/wav;base64,YXVkaW8=".into(),
                },
            },
        ]);
        let turns =
            build_turns_from_rollout_items(&[RolloutItem::EventMsg(item.as_legacy_event())]);

        assert_eq!(
            serde_json::to_value(&turns[0].items[0]).unwrap()["content"],
            serde_json::json!([
                {"type": "audio", "fileId": "file_audio"},
                {"type": "audio", "url": "data:audio/wav;base64,YXVkaW8="},
            ]),
        );
    }

    #[test]
    fn ignores_user_message_item_lifecycle_events() {
        let turn_id = "turn-1";
        let thread_id = ThreadId::new();
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::ItemStarted(ItemStartedEvent {
                thread_id,
                turn_id: turn_id.to_string(),
                item: CoreTurnItem::UserMessage(CoreUserMessageItem {
                    id: "user-item-id".to_string(),
                    client_id: None,
                    content: Vec::new(),
                }),
                started_at_ms: 0,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn_id.to_string(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 1);
        assert_eq!(
            turns[0].items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "hello".into(),
                    text_elements: Vec::new(),
                }],
            }
        );
    }

    #[test]
    fn rebuilds_sleep_item_from_persisted_completion() {
        let turn_id = "turn-1";
        let thread_id = ThreadId::new();
        let sleep_item = CoreTurnItem::Extension(CoreExtensionItem::Sleep(CoreSleepItem {
            id: "sleep-1".to_string(),
            duration_ms: 1_000,
        }));
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: turn_id.to_string(),
                item: sleep_item,
                started_at_ms: Some(0),
                completed_at_ms: 1_000,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn_id.to_string(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);

        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [&ThreadItemPayload::Sleep(CoreSleepItem {
                id: "sleep-1".to_string(),
                duration_ms: 1_000,
            })]
        );
        assert_eq!(
            (
                turns[0].items[0].started_at_ms,
                turns[0].items[0].completed_at_ms
            ),
            (Some(0), Some(1_000))
        );
    }

    #[test]
    fn indexed_items_stay_with_their_turn_after_rollback() {
        let mut builder = ThreadHistoryBuilder::new();
        let mut expected: Vec<_> = (0..64)
            .map(|i| indexed_sleep_item(&i.to_string(), /*duration_ms*/ 1))
            .collect();
        for turn_id in ["retained", "discarded"] {
            builder.ensure_turn().id = turn_id.into();
            for item in &expected {
                builder.upsert_item_in_current_turn(item.clone());
            }
            builder.finish_current_turn();
            // Reuse IDs at different positions in the other turn.
            expected.reverse();
        }
        builder.handle_thread_rollback(&ThreadRolledBackEvent { num_turns: 1 });
        expected[0] = indexed_sleep_item("0", /*duration_ms*/ 2);
        builder.upsert_item_in_turn_id("retained", expected[0].clone());
        assert_eq!(
            builder.finish()[0].item_payloads().collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn rebuilds_extension_image_generation_item_from_persisted_completion() {
        let turn_id = "turn-1";
        let thread_id = ThreadId::new();
        let saved_path = test_path_buf("/tmp/image-1.png").abs();
        let input_images = vec![ImageGenerationInputImage {
            path: test_path_buf("/tmp/reference.png").abs(),
            sha256: "ab".repeat(32),
        }];
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: turn_id.to_string(),
                item: CoreTurnItem::Extension(CoreExtensionItem::ImageGeneration(
                    ImageGenerationItem {
                        id: "image-1".to_string(),
                        status: "completed".to_string(),
                        revised_prompt: Some("A blue square".to_string()),
                        image: GeneratedImageRef::Inline {
                            result: "cG5n".to_string(),
                        },
                        transparent_background: Some(true),
                        failure: None,
                        saved_path: Some(saved_path.clone()),
                        input_images: input_images.clone(),
                        imagegen_request_id: None,
                        generation_id: None,
                        image_metadata: Default::default(),
                    },
                )),
                started_at_ms: Some(0),
                completed_at_ms: 1_000,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn_id.to_string(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];
        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .map(|item| {
                serde_json::from_value(serde_json::to_value(item).expect("serialize rollout"))
                    .expect("deserialize rollout")
            })
            .collect::<Vec<_>>();

        let turns = build_turns_from_rollout_items(&items);

        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [&ThreadItemPayload::ImageGeneration(ImageGenerationItem {
                id: "image-1".to_string(),
                status: "completed".to_string(),
                revised_prompt: Some("A blue square".to_string()),
                image: GeneratedImageRef::Inline {
                    result: "cG5n".to_string(),
                },
                transparent_background: Some(true),
                failure: None,
                saved_path: Some(saved_path),
                input_images,
                imagegen_request_id: None,
                generation_id: None,
                image_metadata: Default::default(),
            })]
        );
    }

    #[test]
    fn preserves_command_plugin_id_and_redacts_secrets_across_legacy_upsert() {
        let turn_id = "turn-1";
        let thread_id = ThreadId::new();
        let command = vec![
            "git".to_string(),
            "-c".to_string(),
            "http.extraHeader=Authorization: Bearer example_synthetic_bearer_token_123456"
                .to_string(),
            "push".to_string(),
        ];
        let parsed_cmd = vec![ParsedCommand::Unknown {
            cmd: "git -c 'http.extraHeader=Authorization: Bearer example_synthetic_bearer_token_123456' push"
                .to_string(),
        }];
        let command_item = CoreTurnItem::CommandExecution(CoreCommandExecutionItem {
            model_context: None,
            sandbox_type: None,
            id: "exec-1".to_string(),
            plugin_id: Some("sample@openai-curated".to_string()),
            script_path: Some("scripts/run.py".to_string()),
            process_id: Some("pid-1".to_string()),
            command: command.clone(),
            cwd: test_path_buf("/tmp").abs().into(),
            parsed_cmd: parsed_cmd.clone(),
            source: ExecCommandSource::Agent,
            interaction_input: None,
            status: CoreCommandExecutionStatus::Completed,
            aggregated_output: Some("hello world\n".to_string()),
            exit_code: Some(0),
            duration: Some(Duration::from_millis(12)),
        });
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::ExecCommandBegin(ExecCommandBeginEvent {
                call_id: "exec-1".to_string(),
                plugin_id: Some("sample@openai-curated".to_string()),
                script_path: Some("scripts/run.py".to_string()),
                process_id: Some("pid-1".to_string()),
                turn_id: turn_id.to_string(),
                started_at_ms: 0,
                command: command.clone(),
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd: parsed_cmd.clone(),
                source: ExecCommandSource::Agent,
                interaction_input: None,
            }),
            EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: turn_id.to_string(),
                item: command_item,
                started_at_ms: Some(0),
                completed_at_ms: 1_000,
            }),
            EventMsg::ExecCommandEnd(ExecCommandEndEvent {
                call_id: "exec-1".to_string(),
                plugin_id: Some("sample@openai-curated".to_string()),
                script_path: Some("scripts/run.py".to_string()),
                process_id: Some("pid-1".to_string()),
                turn_id: turn_id.to_string(),
                completed_at_ms: 1_000,
                command,
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd,
                source: ExecCommandSource::Agent,
                interaction_input: None,
                aggregated_output: "hello world\n".to_string(),
                exit_code: 0,
                duration: Duration::from_millis(12),
                status: CoreExecCommandStatus::Completed,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn_id.to_string(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();

        assert_eq!(
            build_turns_from_rollout_items(&items[..2])[0]
                .item_payloads()
                .collect::<Vec<_>>(),
            [&ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "exec-1".to_string(),
                plugin_id: Some("sample@openai-curated".to_string()),
                script_path: Some("scripts/run.py".to_string()),
                command: "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' push"
                    .to_string(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: Some("pid-1".to_string()),
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::InProgress,
                command_actions: vec![CommandAction::Unknown {
                    command:
                        "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' push"
                            .to_string(),
                }],
                aggregated_output: None,
                exit_code: None,
                duration_ms: None,
            }]
        );
        let turns = build_turns_from_rollout_items(&items);

        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [&ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "exec-1".to_string(),
                plugin_id: Some("sample@openai-curated".to_string()),
                script_path: Some("scripts/run.py".to_string()),
                command: "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' push"
                    .to_string(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: Some("pid-1".to_string()),
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::Completed,
                command_actions: vec![CommandAction::Unknown {
                    command:
                        "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' push"
                            .to_string(),
                }],
                aggregated_output: Some("hello world\n".to_string()),
                exit_code: Some(0),
                duration_ms: Some(12),
            }]
        );
    }

    #[test]
    fn preserves_user_message_client_id_from_legacy_event() {
        let turn_id = "turn-1";
        let thread_id = ThreadId::new();
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::ItemStarted(ItemStartedEvent {
                thread_id,
                turn_id: turn_id.to_string(),
                item: CoreTurnItem::UserMessage(CoreUserMessageItem {
                    id: "user-item-id".to_string(),
                    client_id: Some("client-message-1".to_string()),
                    content: vec![codex_protocol::user_input::UserInput::Text {
                        text: "hello".into(),
                        text_elements: Vec::new(),
                    }],
                }),
                started_at_ms: 0,
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: Some("client-message-1".to_string()),
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn_id.to_string(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].items,
            [ThreadItem::untimed(ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: Some("client-message-1".to_string()),
                content: vec![UserInput::Text {
                    text: "hello".into(),
                    text_elements: Vec::new(),
                }],
            })]
        );
    }

    #[test]
    fn preserves_agent_message_phase_delivery_and_questions_in_history() {
        let questions = vec![
            AsyncUserInputQuestion {
                title: "Which environment?".into(),
                options: Some(vec!["Staging".into(), "Production".into()]),
            },
            AsyncUserInputQuestion {
                title: "Anything else?".into(),
                options: None,
            },
        ];
        let events = vec![EventMsg::AgentMessage(AgentMessageEvent {
            moderation: None,
            message: "Final reply".into(),
            phase: Some(CoreMessagePhase::FinalAnswer),
            memory_citation: None,
            delivery: Some(AgentMessageDelivery::Async),
            questions: Some(questions.clone()),
        })];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].items[0].payload,
            ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "item-1".into(),
                text: "Final reply".into(),
                phase: Some(CoreMessagePhase::FinalAnswer),
                memory_citation: None,
                delivery: Some(AgentMessageDelivery::Async),
                questions: Some(questions),
            }
        );
    }

    #[test]
    fn replays_file_backed_image_generation_end_events_into_turn_history() {
        let image_metadata = serde_json::Map::from_iter([
            (
                "entries".to_string(),
                serde_json::json!([{"name": "first", "value": 1.5}]),
            ),
            (
                "futureKey".to_string(),
                serde_json::json!({"nestedKey": [0, false, null]}),
            ),
        ]);
        let items = vec![
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-image".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "generate an image".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            })),
            RolloutItem::EventMsg(EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
                call_id: "ig_123".into(),
                status: "completed".into(),
                revised_prompt: Some("final prompt".into()),
                image: GeneratedImageRef::File {
                    file_id: "file_123".into(),
                },
                transparent_background: Some(true),
                failure: Some(
                    codex_extension_items::image_generation::ImageGenerationFailure::UsageLimitExceeded {
                        limit_id: "image_gen".into(),
                        resets_at: Some(1_786_150_800),
                    },
                ),
                saved_path: Some(test_path_buf("/tmp/ig_123.png").abs()),
                input_images: vec![ImageGenerationInputImage {
                    path: test_path_buf("/tmp/reference.png").abs(),
                    sha256: "ab".repeat(32),
                }],
                generation_id: None,
                image_metadata: image_metadata.clone(),
            })),
            RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-image".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            })),
        ];

        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0],
            Turn {
                id: "turn-image".into(),
                root_turn_id: None,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                items_view: TurnItemsView::Full,
                items: vec![
                    ThreadItem::untimed(ThreadItemPayload::UserMessage {
                        id: "item-1".into(),
                        client_id: None,
                        content: vec![UserInput::Text {
                            text: "generate an image".into(),
                            text_elements: Vec::new(),
                        }],
                    }),
                    ThreadItem::untimed(ThreadItemPayload::ImageGeneration(ImageGenerationItem {
                        id: "ig_123".into(),
                        status: "completed".into(),
                        revised_prompt: Some("final prompt".into()),
                        image: GeneratedImageRef::File {
                            file_id: "file_123".into(),
                        },
                        transparent_background: Some(true),
                        failure: Some(
                            codex_extension_items::image_generation::ImageGenerationFailure::UsageLimitExceeded {
                                limit_id: "image_gen".into(),
                                resets_at: Some(1_786_150_800),
                            },
                        ),
                        saved_path: Some(test_path_buf("/tmp/ig_123.png").abs()),
                        input_images: vec![ImageGenerationInputImage {
                    path: test_path_buf("/tmp/reference.png").abs(),
                    sha256: "ab".repeat(32),
                }],
                        imagegen_request_id: None,
                        generation_id: None,
                        image_metadata,
                    })),
                ],
            }
        );
    }

    #[test]
    fn splits_reasoning_when_interleaved() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Turn start".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentReasoning(AgentReasoningEvent {
                text: "first summary".into(),
            }),
            EventMsg::AgentReasoningRawContent(AgentReasoningRawContentEvent {
                text: "first content".into(),
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "interlude".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::AgentReasoning(AgentReasoningEvent {
                text: "second summary".into(),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn.items.len(), 4);

        assert_eq!(
            turn.items[1].payload,
            ThreadItemPayload::Reasoning {
                id: "item-2".into(),
                summary: vec!["first summary".into()],
                content: vec!["first content".into()],
            }
        );
        assert_eq!(
            turn.items[3].payload,
            ThreadItemPayload::Reasoning {
                id: "item-4".into(),
                summary: vec!["second summary".into()],
                content: Vec::new(),
            }
        );
    }

    #[test]
    fn marks_turn_as_interrupted_when_aborted() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Please do the thing".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "Working...".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some("turn-1".into()),
                started_at: None,
                reason: TurnAbortReason::Replaced,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Let's try again".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "Second attempt complete.".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 2);

        let first_turn = &turns[0];
        assert_eq!(first_turn.status, TurnStatus::Interrupted);
        assert_eq!(first_turn.items.len(), 2);
        assert_eq!(
            first_turn.items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-1".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "Please do the thing".into(),
                    text_elements: Vec::new(),
                }],
            }
        );
        assert_eq!(
            first_turn.items[1].payload,
            ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "item-2".into(),
                text: "Working...".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }
        );

        let second_turn = &turns[1];
        assert_eq!(second_turn.status, TurnStatus::Completed);
        assert_eq!(second_turn.items.len(), 2);
        assert_eq!(
            second_turn.items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-3".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "Let's try again".into(),
                    text_elements: Vec::new(),
                }],
            }
        );
        assert_eq!(
            second_turn.items[1].payload,
            ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "item-4".into(),
                text: "Second attempt complete.".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }
        );
    }

    #[test]
    fn drops_last_turns_on_thread_rollback() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "First".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "A1".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "A2".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::ThreadRolledBack(ThreadRolledBackEvent { num_turns: 1 }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Third".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "A3".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "rollout-0");
        assert_eq!(turns[1].id, "rollout-5");
        assert_ne!(turns[0].id, turns[1].id);
        assert_eq!(turns[0].status, TurnStatus::Completed);
        assert_eq!(turns[1].status, TurnStatus::Completed);
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "First".into(),
                        text_elements: Vec::new(),
                    }],
                },
                &ThreadItemPayload::AgentMessage {
                    moderation: None,
                    id: "item-2".into(),
                    text: "A1".into(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                },
            ]
        );
        assert_eq!(
            turns[1].item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::UserMessage {
                    id: "item-3".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "Third".into(),
                        text_elements: Vec::new(),
                    }],
                },
                &ThreadItemPayload::AgentMessage {
                    moderation: None,
                    id: "item-4".into(),
                    text: "A3".into(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                },
            ]
        );
    }

    #[test]
    fn thread_rollback_clears_all_turns_when_num_turns_exceeds_history() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "One".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "A1".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Two".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "A2".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::ThreadRolledBack(ThreadRolledBackEvent { num_turns: 99 }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns, Vec::<Turn>::new());
    }

    #[test]
    fn uses_explicit_turn_boundaries_for_mid_turn_steering() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Start".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "Steer".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(
            turns[0].item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "Start".into(),
                        text_elements: Vec::new(),
                    }],
                },
                &ThreadItemPayload::UserMessage {
                    id: "item-2".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "Steer".into(),
                        text_elements: Vec::new(),
                    }],
                },
            ]
        );
    }

    #[test]
    fn reconstructs_tool_items_from_persisted_completion_events() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "run tools".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::WebSearchEnd(WebSearchEndEvent {
                call_id: "search-1".into(),
                query: "codex".into(),
                action: CoreWebSearchAction::Search {
                    query: Some("codex".into()),
                    queries: None,
                },
                results: Some(vec![serde_json::json!({
                    "type": "text_result",
                    "ref_id": "turn0search0",
                    "url": "https://example.com/codex",
                })]),
            }),
            EventMsg::ExecCommandEnd(ExecCommandEndEvent {
                call_id: "exec-1".into(),
                plugin_id: None,
                script_path: None,
                process_id: Some("pid-1".into()),
                turn_id: "turn-1".into(),
                completed_at_ms: 0,
                command: vec!["echo".into(), "hello world".into()],
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd: vec![ParsedCommand::Unknown {
                    cmd: "echo hello world".into(),
                }],
                source: ExecCommandSource::Agent,
                interaction_input: None,
                aggregated_output: "hello world\n".into(),
                exit_code: 0,
                duration: Duration::from_millis(12),
                status: CoreExecCommandStatus::Completed,
            }),
            EventMsg::McpToolCallEnd(McpToolCallEndEvent {
                turn_id: String::new(),
                call_id: "mcp-1".into(),
                invocation: McpInvocation {
                    server: "docs".into(),
                    environment_id: None,
                    tool: "lookup".into(),
                    arguments: Some(serde_json::json!({"id":"123"})),
                },
                connector_id: None,
                mcp_app_resource_uri: None,
                mcp_app_ui: None,
                link_id: None,
                app_name: None,
                action_name: None,
                plugin_id: None,
                read_only_hint: None,
                duration: Duration::from_millis(8),
                result: Err("boom".into()),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 4);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::WebSearch(WebSearchItem {
                id: "search-1".into(),
                query: "codex".into(),
                action: Some(WebSearchAction::Search {
                    query: Some("codex".into()),
                    queries: None,
                }),
                results: Some(vec![serde_json::json!({
                    "type": "text_result",
                    "ref_id": "turn0search0",
                    "url": "https://example.com/codex",
                })]),
            })
        );
        assert_eq!(
            turns[0].items[2].payload,
            ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "exec-1".into(),
                plugin_id: None,
                script_path: None,
                command: "echo 'hello world'".into(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: Some("pid-1".into()),
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::Completed,
                command_actions: vec![CommandAction::Unknown {
                    command: "echo hello world".into(),
                }],
                aggregated_output: Some("hello world\n".into()),
                exit_code: Some(0),
                duration_ms: Some(12),
            }
        );
        assert_eq!(
            turns[0].items[3].payload,
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".into(),
                server: "docs".into(),
                environment_id: None,
                tool: "lookup".into(),
                status: McpToolCallStatus::Failed,
                arguments: serde_json::json!({"id":"123"}),
                app_context: None,
                mcp_app_resource_uri: None,
                mcp_app_ui: None,
                plugin_id: None,
                read_only_hint: None,
                result: None,
                error: Some(McpToolCallError {
                    message: "boom".into(),
                }),
                duration_ms: Some(8),
            }
        );
    }

    #[test]
    fn reconstructs_mcp_tool_result_meta_from_persisted_completion_events() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::McpToolCallEnd(McpToolCallEndEvent {
                turn_id: String::new(),
                call_id: "mcp-1".into(),
                invocation: McpInvocation {
                    server: "docs".into(),
                    environment_id: None,
                    tool: "lookup".into(),
                    arguments: Some(serde_json::json!({"id":"123"})),
                },
                connector_id: Some("calendar".into()),
                mcp_app_resource_uri: Some("ui://widget/lookup.html".into()),
                mcp_app_ui: None,
                link_id: Some("link_calendar".into()),
                app_name: Some("Calendar".into()),
                action_name: Some("lookup".into()),
                plugin_id: Some("sample@test".into()),
                read_only_hint: Some(false),
                duration: Duration::from_millis(8),
                result: Ok(CallToolResult {
                    content: vec![serde_json::json!({
                        "type": "text",
                        "text": "result"
                    })],
                    structured_content: Some(serde_json::json!({"id":"123"})),
                    is_error: Some(false),
                    meta: Some(serde_json::json!({
                        "ui/resourceUri": "ui://widget/lookup.html"
                    })),
                }),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].items[0].payload,
            ThreadItemPayload::McpToolCall {
                id: "mcp-1".into(),
                server: "docs".into(),
                environment_id: None,
                tool: "lookup".into(),
                status: McpToolCallStatus::Completed,
                arguments: serde_json::json!({"id":"123"}),
                app_context: Some(McpToolCallAppContext {
                    connector_id: "calendar".into(),
                    link_id: Some("link_calendar".into()),
                    resource_uri: Some("ui://widget/lookup.html".into()),
                    app_name: Some("Calendar".into()),
                    action_name: Some("lookup".into()),
                }),
                mcp_app_resource_uri: Some("ui://widget/lookup.html".into()),
                mcp_app_ui: None,
                plugin_id: Some("sample@test".into()),
                read_only_hint: Some(false),
                result: Some(Box::new(McpToolCallResult {
                    content: vec![serde_json::json!({
                        "type": "text",
                        "text": "result"
                    })],
                    structured_content: Some(serde_json::json!({"id":"123"})),
                    meta: Some(serde_json::json!({
                        "ui/resourceUri": "ui://widget/lookup.html"
                    })),
                })),
                error: None,
                duration_ms: Some(8),
            }
        );
    }

    #[test]
    fn reconstructs_dynamic_tool_items_from_request_and_response_events() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "run dynamic tool".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::DynamicToolCallRequest(
                codex_protocol::dynamic_tools::DynamicToolCallRequest {
                    call_id: "dyn-1".into(),
                    turn_id: "turn-1".into(),
                    started_at_ms: 0,
                    namespace: Some("codex_app".into()),
                    tool: "lookup_ticket".into(),
                    arguments: serde_json::json!({"id":"ABC-123"}),
                },
            ),
            EventMsg::DynamicToolCallResponse(DynamicToolCallResponseEvent {
                call_id: "dyn-1".into(),
                turn_id: "turn-1".into(),
                completed_at_ms: 0,
                namespace: Some("codex_app".into()),
                tool: "lookup_ticket".into(),
                arguments: serde_json::json!({"id":"ABC-123"}),
                content_items: vec![
                    CoreDynamicToolCallOutputContentItem::InputText {
                        text: "Ticket is open".into(),
                    },
                    CoreDynamicToolCallOutputContentItem::InputImage {
                        image_url: "data:image/png;base64,AAA".into(),
                    },
                    CoreDynamicToolCallOutputContentItem::InputAudio {
                        audio_url: "data:audio/wav;base64,YXVkaW8=".into(),
                    },
                ],
                success: true,
                error: None,
                duration: Duration::from_millis(42),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::DynamicToolCall {
                id: "dyn-1".into(),
                namespace: Some("codex_app".into()),
                tool: "lookup_ticket".into(),
                arguments: serde_json::json!({"id":"ABC-123"}),
                status: DynamicToolCallStatus::Completed,
                content_items: Some(vec![
                    DynamicToolCallOutputContentItem::InputText {
                        text: "Ticket is open".into(),
                    },
                    DynamicToolCallOutputContentItem::InputImage {
                        image_url: "data:image/png;base64,AAA".into(),
                    },
                    DynamicToolCallOutputContentItem::InputAudio {
                        audio_url: "data:audio/wav;base64,YXVkaW8=".into(),
                    },
                ]),
                success: Some(true),
                duration_ms: Some(42),
            }
        );
    }

    #[test]
    fn reconstructs_declined_exec_and_patch_items() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "run tools".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::ExecCommandEnd(ExecCommandEndEvent {
                call_id: "exec-declined".into(),
                plugin_id: None,
                script_path: None,
                process_id: Some("pid-2".into()),
                turn_id: "turn-1".into(),
                completed_at_ms: 0,
                command: vec!["ls".into()],
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd: vec![ParsedCommand::Unknown { cmd: "ls".into() }],
                source: ExecCommandSource::Agent,
                interaction_input: None,
                aggregated_output: "exec command rejected by user".into(),
                exit_code: -1,
                duration: Duration::ZERO,
                status: CoreExecCommandStatus::Declined,
            }),
            EventMsg::PatchApplyEnd(PatchApplyEndEvent {
                call_id: "patch-declined".into(),
                turn_id: "turn-1".into(),
                stdout: String::new(),
                stderr: "patch rejected by user".into(),
                success: false,
                changes: [(
                    PathBuf::from("README.md"),
                    codex_protocol::protocol::FileChange::Add {
                        content: "hello\n".into(),
                    },
                )]
                .into_iter()
                .collect(),
                status: CorePatchApplyStatus::Declined,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 3);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "exec-declined".into(),
                plugin_id: None,
                script_path: None,
                command: "ls".into(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: Some("pid-2".into()),
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::Declined,
                command_actions: vec![CommandAction::Unknown {
                    command: "ls".into(),
                }],
                aggregated_output: Some("exec command rejected by user".into()),
                exit_code: Some(-1),
                duration_ms: Some(0),
            }
        );
        assert_eq!(
            turns[0].items[2].payload,
            ThreadItemPayload::FileChange {
                id: "patch-declined".into(),
                changes: vec![FileUpdateChange {
                    path: "README.md".into(),
                    kind: PatchChangeKind::Add,
                    diff: "hello\n".into(),
                }],
                status: PatchApplyStatus::Declined,
            }
        );
    }

    #[test]
    fn reconstructs_declined_guardian_command_item() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "review this command".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::GuardianAssessment(GuardianAssessmentEvent {
                review_reason: None,
                model_context: None,
                id: "review-guardian-exec".into(),
                target_item_id: Some("guardian-exec".into()),
                plugin_id: Some("sample@openai-curated".into()),
                script_path: Some("scripts/run.py".into()),
                turn_id: "turn-1".into(),
                started_at_ms: 1_000,
                completed_at_ms: None,
                status: GuardianAssessmentStatus::InProgress,
                risk_level: None,
                user_authorization: None,
                rationale: None,
                decision_source: None,
                action: serde_json::from_value(serde_json::json!({
                    "type": "command",
                    "source": "shell",
                    "command": "rm -rf /tmp/guardian",
                    "cwd": test_path_buf("/tmp"),
                }))
                .expect("guardian action"),
            }),
            EventMsg::GuardianAssessment(GuardianAssessmentEvent {
                review_reason: None,
                model_context: None,
                id: "review-guardian-exec".into(),
                target_item_id: Some("guardian-exec".into()),
                plugin_id: Some("sample@openai-curated".into()),
                script_path: Some("scripts/run.py".into()),
                turn_id: "turn-1".into(),
                started_at_ms: 1_000,
                completed_at_ms: Some(1_042),
                status: GuardianAssessmentStatus::Denied,
                risk_level: Some(codex_protocol::protocol::GuardianRiskLevel::High),
                user_authorization: Some(codex_protocol::protocol::GuardianUserAuthorization::Low),
                rationale: Some("Would delete user data.".into()),
                decision_source: Some(
                    codex_protocol::protocol::GuardianAssessmentDecisionSource::Agent,
                ),
                action: serde_json::from_value(serde_json::json!({
                    "type": "command",
                    "source": "shell",
                    "command": "rm -rf /tmp/guardian",
                    "cwd": test_path_buf("/tmp"),
                }))
                .expect("guardian action"),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        let item = &turns[0].items[1];
        assert_eq!(
            (item.started_at_ms, item.completed_at_ms),
            (Some(1_000), Some(1_042))
        );
        assert_eq!(
            item.payload,
            ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "guardian-exec".into(),
                plugin_id: Some("sample@openai-curated".into()),
                script_path: Some("scripts/run.py".into()),
                command: "rm -rf /tmp/guardian".into(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: None,
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::Declined,
                command_actions: vec![CommandAction::Unknown {
                    command: "rm -rf /tmp/guardian".into(),
                }],
                aggregated_output: None,
                exit_code: None,
                duration_ms: None,
            }
        );
    }

    #[test]
    fn reconstructs_in_progress_guardian_execve_item() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-1".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "run a subcommand".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::GuardianAssessment(GuardianAssessmentEvent {
                review_reason: None,
                model_context: None,
                id: "review-guardian-execve".into(),
                target_item_id: Some("guardian-execve".into()),
                plugin_id: Some("sample@openai-curated".into()),
                script_path: Some("scripts/run.py".into()),
                turn_id: "turn-1".into(),
                started_at_ms: 2_000,
                completed_at_ms: None,
                status: GuardianAssessmentStatus::InProgress,
                risk_level: None,
                user_authorization: None,
                rationale: None,
                decision_source: None,
                action: serde_json::from_value(serde_json::json!({
                    "type": "execve",
                    "source": "shell",
                    "program": "/bin/rm",
                    "argv": ["/usr/bin/rm", "-f", "/tmp/file.sqlite"],
                    "cwd": test_path_buf("/tmp"),
                }))
                .expect("guardian action"),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "guardian-execve".into(),
                plugin_id: Some("sample@openai-curated".into()),
                script_path: Some("scripts/run.py".into()),
                command: "/bin/rm -f /tmp/file.sqlite".into(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: None,
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::InProgress,
                command_actions: vec![CommandAction::Unknown {
                    command: "/bin/rm -f /tmp/file.sqlite".into(),
                }],
                aggregated_output: None,
                exit_code: None,
                duration_ms: None,
            }
        );
    }

    #[test]
    fn assigns_late_legacy_mcp_completion_to_original_turn() {
        use codex_protocol::items::McpToolCallItem;
        use codex_protocol::items::McpToolCallStatus as CoreMcpToolCallStatus;
        use codex_protocol::protocol::HasLegacyEvent;

        let completion = ItemCompletedEvent {
            content_token_count: None,
            thread_id: ThreadId::new(),
            turn_id: "turn-a".into(),
            started_at_ms: None,
            completed_at_ms: 0,
            item: CoreTurnItem::McpToolCall(McpToolCallItem {
                id: "mcp-1".into(),
                server: "slack".into(),
                environment_id: None,
                tool: "search".into(),
                arguments: serde_json::json!({"query": "incident"}),
                connector_id: None,
                mcp_app_resource_uri: None,
                mcp_app_ui: None,
                link_id: None,
                app_name: None,
                action_name: None,
                plugin_id: None,
                read_only_hint: Some(true),
                status: CoreMcpToolCallStatus::Completed,
                result: Some(CallToolResult {
                    content: vec![serde_json::json!({"type": "text", "text": "Found incident"})],
                    structured_content: None,
                    is_error: None,
                    meta: None,
                }),
                error: None,
                duration: Some(Duration::from_millis(8)),
            }),
        };
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                message: "Find related incident discussions".into(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                message: "Explain retry logic while that runs".into(),
                ..Default::default()
            }),
        ];
        let mut items: Vec<_> = events.into_iter().map(RolloutItem::EventMsg).collect();
        let mut expected = build_turns_from_rollout_items(&items);
        expected[0]
            .items
            .push(ThreadItem::untimed(ThreadItemPayload::from(
                completion.item.clone(),
            )));

        let legacy = completion.as_legacy_events(/*show_raw_agent_reasoning*/ false);
        let serialized = serde_json::to_string(&legacy[0]).unwrap();
        items.push(RolloutItem::EventMsg(
            serde_json::from_str(&serialized).unwrap(),
        ));
        assert_eq!(build_turns_from_rollout_items(&items), expected);

        // Old records have no owner, so retain their current-turn fallback.
        let mut old_record: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        old_record.as_object_mut().unwrap().remove("turn_id");
        *items.last_mut().unwrap() =
            RolloutItem::EventMsg(serde_json::from_value(old_record).unwrap());
        let mut expected_old = expected;
        let mcp_item = expected_old[0].items.pop().unwrap();
        expected_old[1].items.push(mcp_item);
        assert_eq!(build_turns_from_rollout_items(&items), expected_old);
    }

    #[test]
    fn assigns_late_exec_completion_to_original_turn() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::ExecCommandEnd(ExecCommandEndEvent {
                call_id: "exec-late".into(),
                plugin_id: None,
                script_path: None,
                process_id: Some("pid-42".into()),
                turn_id: "turn-a".into(),
                completed_at_ms: 0,
                command: vec!["echo".into(), "done".into()],
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd: vec![ParsedCommand::Unknown {
                    cmd: "echo done".into(),
                }],
                source: ExecCommandSource::Agent,
                interaction_input: None,
                aggregated_output: "done\n".into(),
                exit_code: 0,
                duration: Duration::from_millis(5),
                status: CoreExecCommandStatus::Completed,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-b".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(turns[1].id, "turn-b");
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(turns[1].items.len(), 1);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::CommandExecution {
                model_context: None,
                sandbox_type: None,
                id: "exec-late".into(),
                plugin_id: None,
                script_path: None,
                command: "echo done".into(),
                cwd: test_path_buf("/tmp").abs().into(),
                process_id: Some("pid-42".into()),
                source: CommandExecutionSource::Agent,
                status: CommandExecutionStatus::Completed,
                command_actions: vec![CommandAction::Unknown {
                    command: "echo done".into(),
                }],
                aggregated_output: Some("done\n".into()),
                exit_code: Some(0),
                duration_ms: Some(5),
            }
        );
    }

    #[test]
    fn drops_late_turn_scoped_item_for_unknown_turn_id() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::ExecCommandEnd(ExecCommandEndEvent {
                call_id: "exec-unknown-turn".into(),
                plugin_id: None,
                script_path: None,
                process_id: Some("pid-42".into()),
                turn_id: "turn-missing".into(),
                completed_at_ms: 0,
                command: vec!["echo".into(), "done".into()],
                cwd: test_path_buf("/tmp").abs().into(),
                parsed_cmd: vec![ParsedCommand::Unknown {
                    cmd: "echo done".into(),
                }],
                source: ExecCommandSource::Agent,
                interaction_input: None,
                aggregated_output: "done\n".into(),
                exit_code: 0,
                duration: Duration::from_millis(5),
                status: CoreExecCommandStatus::Completed,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-b".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let mut builder = ThreadHistoryBuilder::new();
        for event in &events {
            builder.handle_event(event);
        }
        let turns = builder.finish();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(turns[1].id, "turn-b");
        assert_eq!(turns[0].items.len(), 1);
        assert_eq!(turns[1].items.len(), 1);
        assert_eq!(
            turns[1].items[0].payload,
            ThreadItemPayload::UserMessage {
                id: "item-2".into(),
                client_id: None,
                content: vec![UserInput::Text {
                    text: "second".into(),
                    text_elements: Vec::new(),
                }],
            }
        );
    }

    #[test]
    fn live_paginated_turn_releases_superseded_agent_text() {
        let mut builder = ThreadHistoryBuilder::new();
        let turn_id = builder.ensure_turn().id.clone();
        for (id, text) in [
            ("a", "old"),
            ("b", "draft"),
            ("b", "corrected"),
            ("c", "latest"),
        ] {
            builder.handle_live_paginated_event(&EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id: ThreadId::default(),
                turn_id: turn_id.clone(),
                item: CoreTurnItem::AgentMessage(codex_protocol::items::AgentMessageItem {
                    moderation: None,
                    id: id.into(),
                    content: vec![codex_protocol::items::AgentMessageContent::Text {
                        text: text.into(),
                    }],
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                }),
                started_at_ms: None,
                completed_at_ms: 1,
            }));
        }
        let mut texts = builder.current_turn.unwrap().items.into_iter().map(|item| {
            let ThreadItemPayload::AgentMessage { text, .. } = item else {
                panic!("expected assistant item")
            };
            text
        });
        assert_eq!(texts.next().unwrap().capacity(), 0);
        assert_eq!(texts.collect::<Vec<_>>(), ["corrected", "latest"]);
    }

    #[test]
    fn active_turn_summary_preserves_selection_and_completed_metadata() {
        let mut builder = ThreadHistoryBuilder::new();
        assert_eq!(
            builder.active_turn_snapshot_with_items_view(TurnItemsView::Summary),
            None
        );
        builder.handle_event(&EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: "turn-1".into(),
            root_turn_id: None,
            trace_id: None,
            started_at: Some(100),
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        }));
        builder.handle_event(&EventMsg::UserMessage(UserMessageEvent {
            message: "first".into(),
            ..Default::default()
        }));
        let first_user = builder.active_turn_snapshot().unwrap().items[0].clone();
        builder.handle_event(&EventMsg::UserMessage(UserMessageEvent {
            message: "steering".into(),
            ..Default::default()
        }));
        for message in ["draft", "answer"] {
            builder.handle_event(&EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: message.into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }));
        }
        let final_agent = builder
            .active_turn_snapshot()
            .unwrap()
            .items
            .last()
            .unwrap()
            .clone();
        builder.handle_event(&EventMsg::AgentReasoning(AgentReasoningEvent {
            text: "not included in the summary".repeat(1024),
        }));
        let mut expected = builder.active_turn_snapshot().unwrap();
        expected.items = vec![first_user, final_agent];
        expected.items_view = TurnItemsView::Summary;
        assert_eq!(
            builder.active_turn_snapshot_with_items_view(TurnItemsView::Summary),
            Some(expected.clone())
        );
        builder.handle_event(&EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: "turn-1".into(),
            started_at: Some(100),
            last_agent_message: None,
            error: None,
            completed_at: Some(102),
            duration_ms: Some(2_000),
            time_to_first_token_ms: None,
        }));
        expected.status = TurnStatus::Completed;
        expected.completed_at = Some(102);
        expected.duration_ms = Some(2_000);
        assert_eq!(
            builder.active_turn_snapshot_with_items_view(TurnItemsView::Summary),
            Some(expected)
        );
        assert_eq!(
            builder.active_turn_snapshot_with_items_view(TurnItemsView::NotLoaded),
            builder.active_turn_metadata_snapshot().map(Turn::from)
        );
    }

    #[test]
    fn active_turn_metadata_snapshot_tracks_turn_lifecycle() {
        let mut builder = ThreadHistoryBuilder::new();
        assert_eq!(builder.active_turn_metadata_snapshot(), None);
        builder.handle_event(&EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: "turn-1".into(),
            root_turn_id: Some("root-turn".into()),
            trace_id: None,
            started_at: Some(100),
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        }));
        builder.handle_event(&EventMsg::UserMessage(UserMessageEvent {
            message: "hello".into(),
            ..Default::default()
        }));
        let mut expected = ThreadHistoryTurnMetadata {
            turn_id: "turn-1".into(),
            root_turn_id: Some("root-turn".into()),
            error: None,
            status: TurnStatus::InProgress,
            started_at: Some(100),
            completed_at: None,
            duration_ms: None,
        };
        assert_eq!(
            builder.active_turn_metadata_snapshot(),
            Some(expected.clone())
        );
        assert_eq!(builder.active_turn_snapshot().unwrap().items.len(), 1);
        assert_eq!(
            builder.active_turn_snapshot().unwrap().root_turn_id,
            expected.root_turn_id
        );

        builder.handle_event(&EventMsg::TurnComplete(TurnCompleteEvent {
            root_turn_id: None,
            turn_id: "turn-1".into(),
            started_at: Some(100),
            last_agent_message: None,
            error: None,
            completed_at: Some(102),
            duration_ms: Some(2_000),
            time_to_first_token_ms: None,
        }));
        expected.status = TurnStatus::Completed;
        expected.completed_at = Some(102);
        expected.duration_ms = Some(2_000);
        assert_eq!(
            builder.active_turn_metadata_snapshot(),
            Some(expected.clone())
        );
        assert_eq!(
            builder.active_turn_snapshot_with_items_view(TurnItemsView::NotLoaded),
            Some(Turn::from(expected.clone()))
        );
        assert_eq!(builder.active_turn_snapshot().unwrap().items.len(), 1);
        assert_eq!(builder.finish()[0].root_turn_id, expected.root_turn_id);
    }

    #[test]
    fn patch_apply_begin_updates_active_turn_snapshot_with_file_change() {
        let turn_id = "turn-1";
        let mut builder = ThreadHistoryBuilder::new();
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "apply patch".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::PatchApplyBegin(PatchApplyBeginEvent {
                call_id: "patch-call".into(),
                turn_id: turn_id.to_string(),
                auto_approved: false,
                changes: [(
                    PathBuf::from("README.md"),
                    codex_protocol::protocol::FileChange::Add {
                        content: "hello\n".into(),
                    },
                )]
                .into_iter()
                .collect(),
            }),
        ];

        for event in &events {
            builder.handle_event(event);
        }

        let snapshot = builder
            .active_turn_snapshot()
            .expect("active turn snapshot");
        assert_eq!(snapshot.id, turn_id);
        assert_eq!(snapshot.status, TurnStatus::InProgress);
        assert_eq!(
            snapshot.item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "apply patch".into(),
                        text_elements: Vec::new(),
                    }],
                },
                &ThreadItemPayload::FileChange {
                    id: "patch-call".into(),
                    changes: vec![FileUpdateChange {
                        path: "README.md".into(),
                        kind: PatchChangeKind::Add,
                        diff: "hello\n".into(),
                    }],
                    status: PatchApplyStatus::InProgress,
                },
            ]
        );
    }

    #[test]
    fn apply_patch_approval_request_updates_active_turn_snapshot_with_file_change() {
        let turn_id = "turn-1";
        let mut builder = ThreadHistoryBuilder::new();
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: turn_id.to_string(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "apply patch".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::ApplyPatchApprovalRequest(ApplyPatchApprovalRequestEvent {
                call_id: "patch-call".into(),
                turn_id: turn_id.to_string(),
                started_at_ms: 1_250,
                changes: [(
                    PathBuf::from("README.md"),
                    codex_protocol::protocol::FileChange::Add {
                        content: "hello\n".into(),
                    },
                )]
                .into_iter()
                .collect(),
                reason: None,
                grant_root: None,
            }),
        ];

        for event in &events {
            builder.handle_event(event);
        }

        let snapshot = builder
            .active_turn_snapshot()
            .expect("active turn snapshot");
        assert_eq!(snapshot.id, turn_id);
        assert_eq!(snapshot.status, TurnStatus::InProgress);
        assert_eq!(snapshot.items[1].started_at_ms, Some(1_250));
        assert_eq!(
            snapshot.item_payloads().collect::<Vec<_>>(),
            [
                &ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "apply patch".into(),
                        text_elements: Vec::new(),
                    }],
                },
                &ThreadItemPayload::FileChange {
                    id: "patch-call".into(),
                    changes: vec![FileUpdateChange {
                        path: "README.md".into(),
                        kind: PatchChangeKind::Add,
                        diff: "hello\n".into(),
                    }],
                    status: PatchApplyStatus::InProgress,
                },
            ]
        );
    }

    #[test]
    fn late_turn_complete_does_not_close_active_turn() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "still in b".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-b".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(turns[1].id, "turn-b");
        assert_eq!(turns[1].items.len(), 2);
    }

    #[test]
    fn late_turn_complete_with_embedded_error_preserves_active_turn() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: Some(30),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: Some(10),
                last_agent_message: None,
                error: Some(ErrorEvent {
                    misalignment: None,
                    message: "Selected model is at capacity. Please try a different model.".into(),
                    codex_error_info: Some(CodexErrorInfo::PolicyCapacityUnavailable),
                }),
                completed_at: Some(20),
                duration_ms: Some(10_000),
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();

        assert_eq!(
            build_turns_from_rollout_items(&items),
            vec![
                Turn {
                    id: "turn-a".into(),
                    root_turn_id: None,
                    items_view: TurnItemsView::Full,
                    items: vec![ThreadItem::untimed(ThreadItemPayload::UserMessage {
                        id: "item-1".into(),
                        client_id: None,
                        content: vec![UserInput::Text {
                            text: "first".into(),
                            text_elements: Vec::new(),
                        }],
                    })],
                    status: TurnStatus::Failed,
                    error: Some(TurnError {
                        misalignment: None,
                        message: "Selected model is at capacity. Please try a different model."
                            .into(),
                        codex_error_info: Some(
                            crate::protocol::v2::CodexErrorInfo::PolicyCapacityUnavailable,
                        ),
                        additional_details: None,
                    }),
                    started_at: Some(10),
                    completed_at: Some(20),
                    duration_ms: Some(10_000),
                },
                Turn {
                    id: "turn-b".into(),
                    root_turn_id: None,
                    items_view: TurnItemsView::Full,
                    items: vec![ThreadItem::untimed(ThreadItemPayload::UserMessage {
                        id: "item-2".into(),
                        client_id: None,
                        content: vec![UserInput::Text {
                            text: "second".into(),
                            text_elements: Vec::new(),
                        }],
                    })],
                    status: TurnStatus::InProgress,
                    error: None,
                    started_at: Some(30),
                    completed_at: None,
                    duration_ms: None,
                },
            ]
        );
    }

    #[test]
    fn late_turn_aborted_does_not_interrupt_active_turn() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-b".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some("turn-a".into()),
                started_at: None,
                reason: TurnAbortReason::Replaced,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "still in b".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(turns[1].id, "turn-b");
        assert_eq!(turns[1].status, TurnStatus::InProgress);
        assert_eq!(turns[1].items.len(), 2);
    }

    #[test]
    fn preserves_compaction_only_turn() {
        let items = vec![
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-compact".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::Compacted(Box::new(CompactedItem {
                message: String::new(),
                replacement_history: None,
                retained_context: None,
                guardian_history: None,
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
                resume_metadata: None,
            })),
            RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-compact".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            })),
        ];

        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(
            turns,
            vec![Turn {
                id: "turn-compact".into(),
                root_turn_id: None,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                items_view: TurnItemsView::Full,
                items: Vec::new(),
            }]
        );
    }

    #[test]
    fn reconstructs_collab_resume_end_item() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "resume agent".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::CollabResumeEnd(codex_protocol::protocol::CollabResumeEndEvent {
                call_id: "resume-1".into(),
                completed_at_ms: 2_000,
                sender_thread_id: ThreadId::try_from("00000000-0000-0000-0000-000000000001")
                    .expect("valid sender thread id"),
                receiver_thread_id: ThreadId::try_from("00000000-0000-0000-0000-000000000002")
                    .expect("valid receiver thread id"),
                receiver_agent_nickname: None,
                receiver_agent_role: None,
                status: AgentStatus::Completed(None),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        let item = &turns[0].items[1];
        assert_eq!(
            (item.started_at_ms, item.completed_at_ms),
            (None, Some(2_000))
        );
        assert_eq!(
            item.payload,
            ThreadItemPayload::CollabAgentToolCall {
                id: "resume-1".into(),
                tool: CollabAgentTool::ResumeAgent,
                status: CollabAgentToolCallStatus::Completed,
                sender_thread_id: "00000000-0000-0000-0000-000000000001".into(),
                receiver_thread_ids: vec!["00000000-0000-0000-0000-000000000002".into()],
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: [(
                    "00000000-0000-0000-0000-000000000002".into(),
                    CollabAgentState {
                        status: crate::protocol::v2::CollabAgentStatus::Completed,
                        message: None,
                    },
                )]
                .into_iter()
                .collect(),
            }
        );
    }

    #[test]
    fn reconstructs_collab_spawn_end_item_with_model_metadata() {
        let sender_thread_id = ThreadId::try_from("00000000-0000-0000-0000-000000000001")
            .expect("valid sender thread id");
        let spawned_thread_id = ThreadId::try_from("00000000-0000-0000-0000-000000000002")
            .expect("valid receiver thread id");
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "spawn agent".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::CollabAgentSpawnEnd(codex_protocol::protocol::CollabAgentSpawnEndEvent {
                call_id: "spawn-1".into(),
                completed_at_ms: 0,
                sender_thread_id,
                new_thread_id: Some(spawned_thread_id),
                new_agent_nickname: Some("Scout".into()),
                new_agent_role: Some("explorer".into()),
                prompt: "inspect the repo".into(),
                model: "gpt-5.4-mini".into(),
                reasoning_effort: codex_protocol::openai_models::ReasoningEffort::Medium,
                status: AgentStatus::Running,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::CollabAgentToolCall {
                id: "spawn-1".into(),
                tool: CollabAgentTool::SpawnAgent,
                status: CollabAgentToolCallStatus::Completed,
                sender_thread_id: "00000000-0000-0000-0000-000000000001".into(),
                receiver_thread_ids: vec!["00000000-0000-0000-0000-000000000002".into()],
                prompt: Some("inspect the repo".into()),
                model: Some("gpt-5.4-mini".into()),
                reasoning_effort: Some(codex_protocol::openai_models::ReasoningEffort::Medium),
                agents_states: [(
                    "00000000-0000-0000-0000-000000000002".into(),
                    CollabAgentState {
                        status: crate::protocol::v2::CollabAgentStatus::Running,
                        message: None,
                    },
                )]
                .into_iter()
                .collect(),
            }
        );
    }

    #[test]
    fn reconstructs_interrupted_send_input_as_completed_collab_call() {
        // `send_input(interrupt=true)` first stops the child's active turn, then redirects it with
        // new input. The transient interrupted status should remain visible in agent state, but the
        // collab tool call itself is still a successful redirect rather than a failed operation.
        let sender = ThreadId::try_from("00000000-0000-0000-0000-000000000001")
            .expect("valid sender thread id");
        let receiver = ThreadId::try_from("00000000-0000-0000-0000-000000000002")
            .expect("valid receiver thread id");
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "redirect".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::CollabAgentInteractionBegin(
                codex_protocol::protocol::CollabAgentInteractionBeginEvent {
                    call_id: "send-1".into(),
                    started_at_ms: 0,
                    sender_thread_id: sender,
                    receiver_thread_id: receiver,
                    prompt: "new task".into(),
                },
            ),
            EventMsg::CollabAgentInteractionEnd(
                codex_protocol::protocol::CollabAgentInteractionEndEvent {
                    call_id: "send-1".into(),
                    completed_at_ms: 0,
                    sender_thread_id: sender,
                    receiver_thread_id: receiver,
                    receiver_agent_nickname: None,
                    receiver_agent_role: None,
                    prompt: "new task".into(),
                    status: AgentStatus::Interrupted,
                },
            ),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::CollabAgentToolCall {
                id: "send-1".into(),
                tool: CollabAgentTool::SendInput,
                status: CollabAgentToolCallStatus::Completed,
                sender_thread_id: sender.to_string(),
                receiver_thread_ids: vec![receiver.to_string()],
                prompt: Some("new task".into()),
                model: None,
                reasoning_effort: None,
                agents_states: [(
                    receiver.to_string(),
                    CollabAgentState {
                        status: crate::protocol::v2::CollabAgentStatus::Interrupted,
                        message: None,
                    },
                )]
                .into_iter()
                .collect(),
            }
        );
    }

    #[test]
    fn rollback_failed_error_does_not_mark_turn_failed() {
        let events = vec![
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "done".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            }),
            EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "rollback failed".into(),
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TurnStatus::Completed);
        assert_eq!(turns[0].error, None);
    }

    #[test]
    fn out_of_turn_error_does_not_create_or_fail_a_turn() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
            EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "request-level failure".into(),
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0],
            Turn {
                id: "turn-a".into(),
                root_turn_id: None,
                status: TurnStatus::Completed,
                error: None,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                items_view: TurnItemsView::Full,
                items: vec![ThreadItem::untimed(ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "hello".into(),
                        text_elements: Vec::new(),
                    }],
                })],
            }
        );
    }

    #[test]
    fn error_then_turn_complete_preserves_failed_status() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::Error(ErrorEvent {
                misalignment: None,
                message: "stream failure".into(),
                codex_error_info: Some(CodexErrorInfo::ResponseStreamDisconnected {
                    http_status_code: Some(502),
                }),
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();
        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, "turn-a");
        assert_eq!(turns[0].status, TurnStatus::Failed);
        assert_eq!(
            turns[0].error,
            Some(TurnError {
                misalignment: None,
                message: "stream failure".into(),
                codex_error_info: Some(
                    crate::protocol::v2::CodexErrorInfo::ResponseStreamDisconnected {
                        http_status_code: Some(502),
                    }
                ),
                additional_details: None,
            })
        );
    }

    #[test]
    fn turn_complete_with_embedded_error_marks_turn_failed() {
        let events = vec![
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
            EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "retry me".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: Some(10),
                last_agent_message: None,
                error: Some(ErrorEvent {
                    misalignment: None,
                    message: "Selected model is at capacity. Please try a different model.".into(),
                    codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
                }),
                completed_at: Some(20),
                duration_ms: Some(10_000),
                time_to_first_token_ms: None,
            }),
        ];

        let items = events
            .into_iter()
            .map(RolloutItem::EventMsg)
            .collect::<Vec<_>>();

        assert_eq!(
            build_turns_from_rollout_items(&items),
            vec![Turn {
                id: "turn-a".into(),
                root_turn_id: None,
                items_view: TurnItemsView::Full,
                items: vec![ThreadItem::untimed(ThreadItemPayload::UserMessage {
                    id: "item-1".into(),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: "retry me".into(),
                        text_elements: Vec::new(),
                    }],
                })],
                status: TurnStatus::Failed,
                error: Some(TurnError {
                    misalignment: None,
                    message: "Selected model is at capacity. Please try a different model.".into(),
                    codex_error_info: Some(crate::protocol::v2::CodexErrorInfo::ServerOverloaded),
                    additional_details: None,
                }),
                started_at: Some(10),
                completed_at: Some(20),
                duration_ms: Some(10_000),
            }]
        );
    }

    #[test]
    fn rebuilds_hook_prompt_items_from_rollout_response_items() {
        let mut hook_prompt = build_hook_prompt_message(&[
            CoreHookPromptFragment::from_single_hook("Retry with tests.", "hook-run-1"),
            CoreHookPromptFragment::from_single_hook("Then summarize cleanly.", "hook-run-2"),
        ])
        .expect("hook prompt message");
        hook_prompt.set_id(Some(codex_protocol::ResponseItemId::from_server(
            "msg_hook".to_owned(),
        )));
        let items = vec![
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            })),
            RolloutItem::ResponseItem(hook_prompt.into()),
            RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            })),
        ];

        let turns = build_turns_from_rollout_items(&items);

        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].items.len(), 2);
        assert_eq!(
            turns[0].items[1].payload,
            ThreadItemPayload::HookPrompt {
                id: turns[0].items[1].id().to_string(),
                fragments: vec![
                    crate::protocol::v2::HookPromptFragment {
                        text: "Retry with tests.".into(),
                        hook_run_id: "hook-run-1".into(),
                    },
                    crate::protocol::v2::HookPromptFragment {
                        text: "Then summarize cleanly.".into(),
                        hook_run_id: "hook-run-2".into(),
                    },
                ],
            }
        );
    }

    #[test]
    fn legacy_wait_end_preserves_canonical_failure() {
        use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
        use codex_protocol::items::CollabAgentToolCallItem;
        use codex_protocol::items::CollabAgentToolCallStatus as CoreCollabAgentToolCallStatus;
        use codex_protocol::protocol::HasLegacyEvent;

        let mut builder = ThreadHistoryBuilder::new();
        let thread_id = ThreadId::new();
        let completed = ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: builder.ensure_turn().id.clone(),
            item: CoreTurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
                id: "wait-1".into(),
                tool: CoreCollabAgentTool::Wait,
                status: CoreCollabAgentToolCallStatus::Failed,
                sender_thread_id: thread_id,
                receiver_thread_ids: Vec::new(),
                receiver_agents: Vec::new(),
                prompt: None,
                model: None,
                reasoning_effort: None,
                agents_states: HashMap::new(),
            }),
            started_at_ms: None,
            completed_at_ms: 1,
        };
        let legacy = completed
            .as_legacy_events(/*show_raw_agent_reasoning*/ false)
            .pop()
            .expect("legacy wait completion");
        let expected = ThreadItem::from(&completed);
        builder.handle_event(&EventMsg::ItemCompleted(completed));

        assert!(builder.handle_event_with_changes(&legacy).is_empty());
        assert_eq!(
            builder.active_turn_snapshot().expect("active turn").items,
            [expected]
        );
    }

    #[test]
    fn canonical_hook_prompt_completion_updates_turn_history() {
        let hook_prompt = CoreTurnItem::HookPrompt(codex_protocol::items::HookPromptItem {
            id: "hook-prompt-1".into(),
            fragments: vec![CoreHookPromptFragment::from_single_hook(
                "Retry with tests.",
                "hook-run-1",
            )],
        });
        let expected_item = ThreadItem {
            payload: ThreadItemPayload::from(hook_prompt.clone()),
            started_at_ms: Some(10),
            completed_at_ms: Some(20),
        };
        let mut builder = ThreadHistoryBuilder::new();
        builder.handle_event(&EventMsg::TurnStarted(TurnStartedEvent {
            turn_attribution: None,
            turn_id: "turn-a".into(),
            root_turn_id: None,
            trace_id: None,
            started_at: None,
            model_context_window: None,
            collaboration_mode_kind: Default::default(),
        }));
        let changes =
            builder.handle_event_with_changes(&EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id: ThreadId::new(),
                turn_id: "turn-a".into(),
                item: hook_prompt,
                started_at_ms: Some(10),
                completed_at_ms: 20,
            }));

        let snapshot = builder.active_turn_snapshot().expect("active turn");
        assert_eq!(snapshot.items, [expected_item]);
        assert_eq!(changes.changed_items[0].item, snapshot.items[0]);
    }

    #[test]
    fn completed_sub_agent_activity_updates_completed_parent_turn() {
        use codex_protocol::protocol::HasLegacyEvent;

        let child_thread_id = ThreadId::new();
        let child_path = codex_protocol::AgentPath::root()
            .join("worker")
            .expect("worker path");
        let spawn = ItemCompletedEvent {
            content_token_count: None,
            thread_id: ThreadId::new(),
            turn_id: "turn-a".into(),
            item: CoreTurnItem::SubAgentActivity(CoreSubAgentActivityItem {
                model: Some("gpt-5".into()),
                reasoning_effort: Some(codex_protocol::openai_models::ReasoningEffort::High),
                id: "spawn-child".into(),
                kind: CoreSubAgentActivityKind::Started,
                agent_thread_id: child_thread_id,
                agent_path: child_path.clone(),
            }),
            started_at_ms: Some(1),
            completed_at_ms: 2,
        };
        let expected_spawn = ThreadItemPayload::from(spawn.item.clone());
        let legacy_spawn = spawn
            .as_legacy_events(/*show_raw_agent_reasoning*/ false)
            .pop()
            .expect("legacy spawn activity");
        let crate::ServerNotification::ItemCompleted(notification) =
            crate::item_event_to_server_notification(legacy_spawn.clone(), "parent", "turn-a")
        else {
            panic!("expected item completed");
        };
        assert_eq!(
            (notification.item.payload, notification.completed_at_ms),
            (expected_spawn.clone(), 2)
        );
        for spawn in [EventMsg::ItemCompleted(spawn), legacy_spawn] {
            let items = vec![
                RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                    turn_attribution: None,
                    turn_id: "turn-a".into(),
                    root_turn_id: None,
                    trace_id: None,
                    started_at: None,
                    model_context_window: None,
                    collaboration_mode_kind: Default::default(),
                })),
                RolloutItem::EventMsg(spawn),
                RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                    root_turn_id: None,
                    turn_id: "turn-a".into(),
                    started_at: None,
                    last_agent_message: None,
                    error: None,
                    completed_at: None,
                    duration_ms: None,
                    time_to_first_token_ms: None,
                })),
                RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
                    content_token_count: None,
                    thread_id: ThreadId::new(),
                    turn_id: "turn-a".into(),
                    item: CoreTurnItem::SubAgentActivity(CoreSubAgentActivityItem {
                        model: None,
                        reasoning_effort: None,
                        id: "child-turn-completed".into(),
                        kind: CoreSubAgentActivityKind::Completed,
                        agent_thread_id: child_thread_id,
                        agent_path: child_path.clone(),
                    }),
                    started_at_ms: None,
                    completed_at_ms: 0,
                })),
            ];

            let turns = build_turns_from_rollout_items(&items);

            assert_eq!(turns.len(), 1);
            assert_eq!(
                turns[0].item_payloads().collect::<Vec<_>>(),
                [
                    &expected_spawn,
                    &ThreadItemPayload::SubAgentActivity {
                        model: None,
                        reasoning_effort: None,
                        id: "child-turn-completed".into(),
                        kind: crate::protocol::v2::SubAgentActivityKind::Completed,
                        agent_thread_id: child_thread_id.to_string(),
                        agent_path: "/root/worker".into(),
                    },
                ]
            );
        }
    }

    #[test]
    fn ignores_plain_user_response_items_in_rollout_replay() {
        let items = vec![
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::ResponseItem(
                codex_protocol::models::ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: Some(codex_protocol::ResponseItemId::with_suffix("msg", "1")),
                    role: "user".into(),
                    content: vec![codex_protocol::models::ContentItem::InputText {
                        text: "plain text".into(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                }
                .into(),
            ),
            RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            })),
        ];

        let turns = build_turns_from_rollout_items(&items);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].items.is_empty());
    }

    #[test]
    fn changed_rollout_item_reports_new_item_snapshot() {
        let mut builder = ThreadHistoryBuilder::new();

        let changes = builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(
            EventMsg::UserMessage(UserMessageEvent {
                client_id: Some("client-message-1".into()),
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            }),
        ));
        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "rollout-0".into(),
                    item: ThreadItem::untimed(ThreadItemPayload::UserMessage {
                        id: "item-1".into(),
                        client_id: Some("client-message-1".into()),
                        content: vec![UserInput::Text {
                            text: "hello".into(),
                            text_elements: Vec::new(),
                        }],
                    })
                }],
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: "rollout-0".into(),
                    root_turn_id: None,
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                }],
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_item_reports_updated_existing_item_snapshot() {
        let mut builder = ThreadHistoryBuilder::new();
        builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(EventMsg::WebSearchBegin(
            WebSearchBeginEvent {
                call_id: "search-1".into(),
            },
        )));

        let changes = builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(
            EventMsg::WebSearchEnd(WebSearchEndEvent {
                call_id: "search-1".into(),
                query: "codex".into(),
                action: CoreWebSearchAction::Search {
                    query: Some("codex".into()),
                    queries: None,
                },
                results: None,
            }),
        ));
        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "rollout-0".into(),
                    item: ThreadItem::untimed(ThreadItemPayload::WebSearch(WebSearchItem {
                        id: "search-1".into(),
                        query: "codex".into(),
                        action: Some(WebSearchAction::Search {
                            query: Some("codex".into()),
                            queries: None,
                        }),
                        results: None,
                    }))
                }],
                changed_turns: Vec::new(),
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_item_reports_streaming_item_mutation() {
        let mut builder = ThreadHistoryBuilder::new();
        builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(EventMsg::AgentReasoning(
            AgentReasoningEvent {
                text: "summary".into(),
            },
        )));

        let changes = builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(
            EventMsg::AgentReasoningRawContent(AgentReasoningRawContentEvent {
                text: "raw content".into(),
            }),
        ));
        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "rollout-0".into(),
                    item: ThreadItem::untimed(ThreadItemPayload::Reasoning {
                        id: "item-1".into(),
                        summary: vec!["summary".into()],
                        content: vec!["raw content".into()],
                    })
                }],
                changed_turns: Vec::new(),
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_item_reports_turn_completion_metadata() {
        let mut builder = ThreadHistoryBuilder::new();

        let start_changes = builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(
            EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: Some("root-turn".into()),
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            }),
        ));
        assert_eq!(
            start_changes,
            ThreadHistoryChangeSet {
                changed_items: Vec::new(),
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: "turn-a".into(),
                    root_turn_id: Some("root-turn".into()),
                    status: TurnStatus::InProgress,
                    error: None,
                    started_at: Some(10),
                    completed_at: None,
                    duration_ms: None,
                }],
                removed_turn_ids: Vec::new(),
            }
        );

        builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            },
        )));
        let complete_changes = builder.handle_rollout_item_with_changes(&RolloutItem::EventMsg(
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: Some(20),
                duration_ms: Some(123),
                time_to_first_token_ms: None,
            }),
        ));

        assert_eq!(
            complete_changes,
            ThreadHistoryChangeSet {
                changed_items: Vec::new(),
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: "turn-a".into(),
                    root_turn_id: Some("root-turn".into()),
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: Some(10),
                    completed_at: Some(20),
                    duration_ms: Some(123),
                }],
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_items_dedupe_updated_item_snapshots() {
        let mut builder = ThreadHistoryBuilder::new();
        let changes = builder.handle_rollout_items_with_changes(&[
            RolloutItem::EventMsg(EventMsg::WebSearchBegin(WebSearchBeginEvent {
                call_id: "search-1".into(),
            })),
            RolloutItem::EventMsg(EventMsg::WebSearchEnd(WebSearchEndEvent {
                call_id: "search-1".into(),
                query: "codex".into(),
                action: CoreWebSearchAction::Search {
                    query: Some("codex".into()),
                    queries: None,
                },
                results: None,
            })),
        ]);
        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: vec![ThreadHistoryItemChange {
                    turn_id: "rollout-0".into(),
                    item: ThreadItem::untimed(ThreadItemPayload::WebSearch(WebSearchItem {
                        id: "search-1".into(),
                        query: "codex".into(),
                        action: Some(WebSearchAction::Search {
                            query: Some("codex".into()),
                            queries: None,
                        }),
                        results: None,
                    }))
                }],
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: "rollout-0".into(),
                    root_turn_id: None,
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                }],
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_items_dedupe_turn_metadata_snapshots() {
        let mut builder = ThreadHistoryBuilder::new();
        let changes = builder.handle_rollout_items_with_changes(&[
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: Some("root-turn".into()),
                trace_id: None,
                started_at: Some(10),
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "turn-a".into(),
                started_at: None,
                last_agent_message: None,
                error: None,
                completed_at: Some(20),
                duration_ms: Some(123),
                time_to_first_token_ms: None,
            })),
        ]);

        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: Vec::new(),
                changed_turns: vec![ThreadHistoryTurnMetadata {
                    turn_id: "turn-a".into(),
                    root_turn_id: Some("root-turn".into()),
                    status: TurnStatus::Completed,
                    error: None,
                    started_at: Some(10),
                    completed_at: Some(20),
                    duration_ms: Some(123),
                }],
                removed_turn_ids: Vec::new(),
            }
        );
    }

    #[test]
    fn changed_rollout_items_drop_prior_changes_for_removed_turns() {
        let mut builder = ThreadHistoryBuilder::new();
        let changes = builder.handle_rollout_items_with_changes(&[
            RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                turn_attribution: None,
                turn_id: "turn-a".into(),
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: Default::default(),
            })),
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello".into(),
                images: None,
                text_elements: Vec::new(),
                local_images: Vec::new(),
                ..Default::default()
            })),
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(ThreadRolledBackEvent {
                num_turns: 1,
            })),
        ]);

        assert_eq!(
            changes,
            ThreadHistoryChangeSet {
                changed_items: Vec::new(),
                changed_turns: Vec::new(),
                removed_turn_ids: vec!["turn-a".into()],
            }
        );
    }
}
