//! Transcript consolidation for finalized streaming agent messages.
//!
//! During streaming, the chat widget emits transient `AgentMessageCell`s so it
//! can animate stable lines into scrollback while keeping the active mutable
//! tail in the bottom pane. Once the answer finishes, the app replaces that
//! stream with a single source-backed `AgentMarkdownCell`, keeping interleaved
//! notices after the answer in their original order. This makes the
//! transcript the canonical owner of the raw markdown source used for future
//! resize re-renders. The retained view preserves its displayed revision before that
//! replacement, then repaints without replaying terminal scrollback.

use std::ops::Range;
use std::sync::Arc;

use super::ThreadView;
use super::view_history::HistoryOutput;
use crate::app_event::ConsolidationScrollbackReflow;
use crate::history_cell;
use crate::history_cell::HistoryCell;
use crate::pager_overlay::Overlay;

impl ThreadView {
    pub(super) fn consolidate_agent_message(
        &mut self,
        output: &mut HistoryOutput<'_>,
        source: history_cell::AgentMarkdownCell,
        emitted_cells: usize,
        scrollback_reflow: ConsolidationScrollbackReflow,
        deferred_history_cell: Option<Box<dyn HistoryCell>>,
    ) -> Option<ConsolidationScrollbackReflow> {
        // Some finalize paths must preserve a last provisional stream cell long
        // enough for queue ordering, then fold it into the canonical
        // source-backed cell during consolidation.
        if let Some(cell) = deferred_history_cell {
            let cell: Arc<dyn HistoryCell> = cell.into();
            if let Some(Overlay::Transcript(t)) = &mut output.overlay {
                t.insert_cell(cell.clone());
            }
            if output.native_width.is_some() {
                self.native_history.defer(&cell);
            }
            self.transcript_cells.push(cell);
        }

        // A notice may follow the last fragment or separate two fragments. Bound
        // the walk by what this controller emitted so an empty stream never
        // claims a previous interrupted answer.
        let is_fragment =
            |cell: &Arc<dyn HistoryCell>| cell.as_any().is::<history_cell::AgentMessageCell>();
        let mut start = self.transcript_cells.len();
        let mut end = start;
        let mut fragments = 0;
        for (index, cell) in self.transcript_cells.iter().enumerate().rev() {
            if fragments == emitted_cells
                || cell.as_any().is::<history_cell::AgentMarkdownCell>()
                || cell.as_any().is::<history_cell::UserHistoryCell>()
                || cell.as_any().is::<history_cell::FinalMessageSeparator>()
            {
                break;
            }
            if is_fragment(cell) {
                if fragments == 0 {
                    end = index + 1;
                }
                start = index;
                fragments += 1;
                if !cell.is_stream_continuation() {
                    break;
                }
            }
        }

        if end - start > fragments {
            if output.native_width.is_none() {
                self.transcript_view
                    .retain_before_regroup(&self.transcript_cells, start..end);
            }
            // Stable partition keeps notices out of the replacement range and
            // preserves their identities in the native output queue.
            self.transcript_cells[start..end].sort_by_key(|cell| !is_fragment(cell));
        }
        self.replace_agent_message(output, start..end, fragments, source, scrollback_reflow)
    }

    pub(super) fn replace_agent_message(
        &mut self,
        output: &mut HistoryOutput<'_>,
        range: Range<usize>,
        fragments: usize,
        source: history_cell::AgentMarkdownCell,
        mut scrollback_reflow: ConsolidationScrollbackReflow,
    ) -> Option<ConsolidationScrollbackReflow> {
        let start = range.start;
        let end = start + fragments;
        if start < end {
            tracing::debug!(
                "ConsolidateAgentMessage: replacing cells [{start}..{end}] with AgentMarkdownCell"
            );
            let consolidated: Arc<dyn HistoryCell> = Arc::new(source);
            self.consolidate_history_range(output, start..end, &consolidated);
            let notices = &self.transcript_cells[end..range.end];
            // Replaying native scrollback clears the terminal's history. Hidden
            // diagnostics and entirely queued answers never split the printed output.
            if !notices.is_empty()
                && let Some(width) = output.native_width
                && scrollback_reflow == ConsolidationScrollbackReflow::IfResizeReflowRan
                && !self.native_history.contains(&consolidated)
            {
                let mode = self.chat_widget.history_render_mode();
                if notices.iter().any(|notice| {
                    !notice
                        .display_hyperlink_lines_for_mode(width, mode)
                        .is_empty()
                }) {
                    scrollback_reflow = ConsolidationScrollbackReflow::Required;
                }
            }
            if let Some(Overlay::Transcript(t)) = &mut output.overlay {
                t.regroup_answer(
                    range.start,
                    &self.transcript_cells[range],
                    fragments,
                    consolidated.clone(),
                );
            }
            self.transcript_cells.splice(start..end, [consolidated]);
        } else {
            tracing::debug!(
                "ConsolidateAgentMessage: no cells to consolidate(start={start}, end={end})",
            );
            if scrollback_reflow != ConsolidationScrollbackReflow::Preserve {
                return Some(ConsolidationScrollbackReflow::IfResizeReflowRan);
            }
        }
        if output.native_width.is_none() {
            self.transcript_reflow.clear_pending_reflow();
            self.transcript_reflow.clear_stream_flags();
            output.redraw = true;
            return None;
        }
        Some(scrollback_reflow)
    }
}
