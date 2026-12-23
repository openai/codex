//! Transcript and active-cell bookkeeping for `ChatWidget`.

use super::HistoryCell;
use super::HistoryRenderMode;
use crate::terminal_hyperlinks::FileEnvironment;
use std::cell::Cell;

/// Identifies the render state that determines an active cell's viewport height.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ActiveCellLayoutCacheKey {
    pub(super) cell_identity: usize,
    pub(super) revision: u64,
    pub(super) width: u16,
    pub(super) render_mode: HistoryRenderMode,
    pub(super) syntax_theme_revision: u64,
}

/// Retains the active cell's semantic and actual wrapped heights independently.
///
/// History cells may override their desired height, so it cannot be substituted for the rendered
/// row count used to keep overflowing content anchored to the bottom of the viewport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ActiveCellLayoutCache {
    pub(super) key: ActiveCellLayoutCacheKey,
    pub(super) desired_height: Option<u16>,
    pub(super) rendered_height: Option<usize>,
}

/// Unfinished source and reply order within a turn. Live prompts have no reply order.
type ReplayedCloudItems = std::collections::HashMap<String, (Option<String>, i64)>;

/// Register the owner at item/started, even when a stream defers rendering the row.
pub(super) struct PendingMcpCall {
    pub(super) turn_id: String,
    pub(super) group: Option<crate::history_cell::ActiveMcpCalls>,
    pub(super) deferred_progress: Option<String>,
}

#[derive(Default)]
pub(super) struct TranscriptState {
    pub(super) active_cell: Option<Box<dyn HistoryCell>>,
    /// Background command rows awaiting an exit, even after turn cleanup or /stop.
    pub(super) pending_command_rows: std::collections::HashSet<String>,
    pub(super) missing_command_result: bool,
    /// First-run guidance stays in the live viewport until the conversation starts.
    pub(super) getting_started: Option<crate::history_cell::PlainHistoryCell>,
    /// Shared retained rows for concurrently running dynamic tools, removed on completion.
    pub(super) dynamic_calls:
        std::collections::HashMap<String, crate::history_cell::DynamicToolCallCell>,
    /// Keep a handle to the original rows if another activity displaces a live MCP call.
    pub(super) mcp_calls: std::collections::HashMap<String, PendingMcpCall>,
    /// Monotonic-ish counter used to invalidate transcript overlay caching.
    pub(super) active_cell_revision: u64,
    /// One bounded entry shared by layout and paint across unchanged active-cell frames.
    pub(super) active_cell_layout: Cell<Option<ActiveCellLayoutCache>>,
    /// Markdown of the most recently completed agent message for whole-response copying.
    pub(super) last_agent_markdown: Option<String>,
    /// Original source of that response, before display sanitization, for exact block copying.
    pub(super) last_agent_source: Option<String>,
    pub(super) last_agent_copy_item: Option<(String, String)>,
    pub(super) last_completed_agent_message: Option<(String, String)>,
    /// Cloud replies and committed live prompts, keyed by turn and item ID.
    pub(super) replayed_cloud_text: Option<std::collections::HashMap<String, ReplayedCloudItems>>,
    /// Optimistically displayed Cloud prompts awaiting an identified history or live receipt.
    pub(super) optimistic_cloud_prompts: std::collections::HashSet<String>,
    /// Local to saved prompt ID for legacy receipts matched by text during replay.
    pub(super) legacy_prompt_ids: std::collections::HashMap<String, String>,
    /// Submission or item ID of the prompt currently being rendered.
    pub(super) cloud_prompt_id: Option<String>,
    /// Original positions within turns containing a view-only interrupted fragment.
    pub(super) interrupted_cloud_order: super::replay::FragmentNeighbors,
    /// Unfinished rows reconciled in place by passive recovery. Their later corrections
    /// must preserve the user's native terminal scrollback.
    pub(super) recovered_cloud_partials: std::collections::HashSet<(String, String)>,
    pub(super) recording_finished_cloud_text: bool,
    pub(super) recovering_cloud_prompt: bool,
    pub(super) recovery_order: Option<std::sync::Arc<crate::thread_transcript::RecoveryOrder>>,
    pub(super) recording_historical_order: Option<i64>,
    /// Turn and item IDs for the agent message currently supplying streamed deltas.
    pub(super) active_streamed_agent_message: Option<(String, String)>,
    /// A start may precede the first delta or be interrupted by another item.
    pub(super) file_environments: std::collections::HashMap<(String, String), FileEnvironment>,
    /// Turn/item identity and raw source of the latest interleaved stream flush.
    pub(super) last_flushed_agent_message: Option<(String, String)>,
    /// Raw markdown of the most recently completed proposed plan.
    pub(super) latest_proposed_plan_markdown: Option<String>,
    /// Observation order shared by assistant replies and proposed plans.
    pub(super) response_order: i64,
    /// Negative positions for replies prepended by older history pages.
    pub(super) older_response_order: i64,
    pub(super) historical_copy_order: Option<i64>,
    /// Last completed response from this turn, independent of provisional copy text.
    pub(super) committed_turn_response: Option<(i64, String)>,
    /// Whether the current turn emitted a plan update.
    pub(super) saw_plan_update_this_turn: bool,
    /// Whether the current turn emitted a proposed plan item that has not been superseded by a
    /// later steer.
    pub(super) saw_plan_item_this_turn: bool,
    /// Latest `update_plan` checklist task counts for terminal-title rendering.
    pub(super) last_plan_progress: Option<(usize, usize)>,
    /// Incremental buffer for streamed plan content.
    pub(super) plan_delta_buffer: String,
    /// True while a plan item is streaming.
    pub(super) plan_item_active: bool,
}

impl TranscriptState {
    pub(super) fn new(active_cell: Option<Box<dyn HistoryCell>>) -> Self {
        Self {
            active_cell,
            ..Self::default()
        }
    }

    pub(super) fn file_environment(&mut self, key: (String, String)) -> FileEnvironment {
        self.file_environments.entry(key).or_default().clone()
    }

    pub(super) fn unfinished_cloud_source(&self, turn: &str, item: &str) -> Option<&str> {
        self.replayed_cloud_text
            .as_ref()?
            .get(turn)?
            .get(item)?
            .0
            .as_deref()
    }

    pub(super) fn has_replayed_cloud_text(&self, turn_id: &str, item_id: &str) -> bool {
        self.replayed_cloud_text
            .as_ref()
            .and_then(|turns| turns.get(turn_id))
            .and_then(|items| items.get(item_id))
            .is_some_and(|(partial, _)| partial.is_none())
    }

    pub(super) fn bump_active_cell_revision(&mut self) {
        // Wrapping avoids overflow; wraparound would require 2^64 bumps and at
        // worst causes a one-time cache-key collision.
        self.active_cell_revision = self.active_cell_revision.wrapping_add(1);
        self.active_cell_layout.set(None);
    }

    /// Remove the active cell and invalidate its layout before its address can be reused.
    pub(super) fn take_active_cell(&mut self) -> Option<Box<dyn HistoryCell>> {
        let active_cell = self.active_cell.take();
        if active_cell.is_some() {
            self.active_cell_layout.set(None);
        }
        active_cell
    }

    pub(super) fn record_agent_markdown(&mut self, markdown: String, source: String) {
        self.last_agent_markdown =
            Some(crate::markdown_render::followup_labels(&markdown).into_owned());
        self.last_agent_source = Some(source);
        self.last_agent_copy_item = None;
        self.historical_copy_order = None;
        self.committed_turn_response = self
            .last_agent_markdown
            .clone()
            .map(|text| (self.response_order, text));
    }

    pub(super) fn reset_copy_history(&mut self) {
        self.last_agent_markdown = None;
        self.last_agent_source = None;
        self.last_agent_copy_item = None;
        self.historical_copy_order = None;
        self.committed_turn_response = None;
    }

    pub(super) fn reset_turn_flags(&mut self) {
        self.committed_turn_response = None;
        self.last_completed_agent_message = None;
        self.active_streamed_agent_message = None;
        self.file_environments.clear();
        self.last_flushed_agent_message = None;
        self.saw_plan_update_this_turn = false;
        self.saw_plan_item_this_turn = false;
        self.latest_proposed_plan_markdown = None;
        self.plan_delta_buffer.clear();
        self.plan_item_active = false;
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn active_cell_revision_wraps() {
        let mut state = TranscriptState {
            active_cell_revision: u64::MAX,
            ..TranscriptState::default()
        };

        state.bump_active_cell_revision();

        assert_eq!(state.active_cell_revision, 0);
    }
}
