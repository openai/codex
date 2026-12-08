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

use ratatui::style::Style;
use std::ops::Range;
use std::sync::Arc;

use super::ThreadView;
use super::view_history::HistoryOutput;
use super::view_history::HistoryPrint;
use crate::app_event::ConsolidationScrollbackReflow;
use crate::history_cell;
use crate::history_cell::HistoryCell;
use crate::pager_overlay::Overlay;
use crate::terminal_hyperlinks::bidi;

impl ThreadView {
    pub(super) fn consolidate_agent_message(
        &mut self,
        output: &mut HistoryOutput<'_>,
        source: history_cell::AgentMarkdownCell,
        emitted_cells: usize,
        mut scrollback_reflow: ConsolidationScrollbackReflow,
        deferred_history_cell: Option<Box<dyn HistoryCell>>,
    ) -> Option<ConsolidationScrollbackReflow> {
        // Some finalize paths must preserve a last provisional stream cell long
        // enough for queue ordering, then fold it into the canonical
        // source-backed cell during consolidation.
        let mut append_table = false;
        let printed_width = self.native_history.streamed_width.take();
        if let Some(cell) = deferred_history_cell {
            let cell: Arc<dyn HistoryCell> = cell.into();
            if let Some(Overlay::Transcript(t)) = &mut output.overlay {
                t.insert_cell(cell.clone());
            }
            if output.native_width.is_some() {
                if scrollback_reflow == ConsolidationScrollbackReflow::VerifyTableRows
                    && output.overlay.is_none()
                    && self.initial_history_replay_buffer.is_none()
                    && !self.transcript_reflow.has_pending_reflow()
                {
                    append_table = !self.native_history.insert(&cell);
                } else {
                    self.native_history.defer(&cell);
                }
            }
            self.transcript_cells.push(cell);
        }

        let (range, fragments) = self.group_stream_fragments::<history_cell::AgentMessageCell>(
            output,
            emitted_cells,
            |cell| cell.as_any().is::<history_cell::AgentMarkdownCell>(),
        );
        // The deferred fragment hasn't been printed. Only append the final
        // render's suffix if the rows already in scrollback are still correct.
        if append_table
            && let Some(width) = output.native_width
            && fragments == emitted_cells
            && range.len() == fragments
            && !range.is_empty()
            && (fragments == 1 || printed_width.is_some())
        {
            let mode = self.chat_widget.history_render_mode();
            let mut lines = if fragments == 1 {
                self.display_lines_for_history_insert(&source, width)
            } else {
                source.scrollback_lines(width, mode)
            };
            let printed_width = printed_width.unwrap_or(width);
            let mut printed = self.transcript_cells[range.start..range.end - 1]
                .iter()
                .flat_map(|cell| cell.scrollback_lines(printed_width, mode))
                .collect::<Vec<_>>();
            if let Some(prefix) = lines.get_mut(..printed.len()) {
                // Compare direction before terminal wrapping splits logical rows.
                if self.chat_widget.bidi_layout {
                    bidi::resolve_paragraphs(&mut printed);
                    bidi::resolve_paragraphs(prefix);
                }
                // Wrapping can move a line's style onto its spans and indent blank rows.
                if printed.iter().zip(prefix).all(|(row, line)| {
                    row.hyperlinks == line.hyperlinks
                        && bidi::row_levels(row) == bidi::row_levels(line)
                        && (row
                            .line
                            .styled_graphemes(Style::default())
                            .eq(line.line.styled_graphemes(Style::default()))
                            || (line.line.spans.is_empty()
                                && row.line.to_string().trim().is_empty()))
                }) {
                    lines.drain(..printed.len());
                    output.print = Some(HistoryPrint::Lines(lines));
                    scrollback_reflow = ConsolidationScrollbackReflow::IfResizeReflowRan;
                }
            }
        }

        self.replace_agent_message(output, range, fragments, source, scrollback_reflow)
    }

    pub(super) fn group_stream_fragments<Fragment: 'static>(
        &mut self,
        output: &mut HistoryOutput<'_>,
        emitted_cells: usize,
        is_boundary: impl Fn(&dyn HistoryCell) -> bool,
    ) -> (Range<usize>, usize) {
        // A notice may follow the last fragment or separate two fragments. Bound
        // the walk by what this controller emitted so an empty stream never
        // claims a previous interrupted answer.
        let is_fragment = |cell: &Arc<dyn HistoryCell>| cell.as_any().is::<Fragment>();
        let mut start = self.transcript_cells.len();
        let mut end = start;
        let mut fragments = 0;
        for (index, cell) in self.transcript_cells.iter().enumerate().rev() {
            if fragments == emitted_cells
                || is_boundary(cell.as_ref())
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
        (start..end, fragments)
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
                t.regroup_stream(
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
