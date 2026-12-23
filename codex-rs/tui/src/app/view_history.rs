//! Apply queued history edits to their owning conversation. Only the focused view
//! has an overlay or native scrollback to update after the retained cells change.

use super::*;
use crate::app_event::ConsolidationScrollbackReflow;
use crate::history_cell::AgentMarkdownCell;
use crate::terminal_hyperlinks::HyperlinkLine;

#[derive(Default)]
pub(super) struct HistoryOutput<'a> {
    pub(super) overlay: Option<&'a mut Overlay>,
    /// Width for native history, including entries queued in a parked view.
    pub(super) native_width: Option<u16>,
    pub(super) print: Option<HistoryPrint>,
    pub(super) refresh_backtrack: bool,
    pub(super) redraw: bool,
}

impl HistoryOutput<'_> {
    pub(super) fn for_view(tui: &tui::Tui, view: &ThreadView) -> Self {
        Self {
            native_width: (!tui.is_owned_screen()).then(|| {
                view.chat_widget
                    .history_wrap_width(tui.terminal.last_known_screen_size.width)
            }),
            ..Default::default()
        }
    }
}

pub(super) enum HistoryPrint {
    TranscriptHint,
    Cell(Arc<dyn HistoryCell>),
    Lines(Vec<HyperlinkLine>),
}

#[derive(Default)]
pub(super) struct StreamOutcome {
    reflow: Option<ConsolidationScrollbackReflow>,
    pub(super) finalizes: bool,
}

impl App {
    pub(super) fn update_history<T>(
        &mut self,
        tui: &mut tui::Tui,
        update: impl FnOnce(&mut ThreadView, &mut HistoryOutput<'_>) -> T,
    ) -> T {
        let view = self.thread_views.current_mut();
        let mut output = HistoryOutput {
            overlay: self.overlay.as_mut(),
            ..HistoryOutput::for_view(tui, view)
        };
        let result = update(view, &mut output);
        let HistoryOutput {
            print,
            refresh_backtrack,
            redraw,
            ..
        } = output;
        match print {
            Some(HistoryPrint::TranscriptHint) => self.insert_transcript_hint(tui),
            Some(HistoryPrint::Cell(cell)) => {
                self.render_inserted_history_cell(tui, &cell);
            }
            Some(HistoryPrint::Lines(lines)) => self.insert_rendered_history_lines(tui, lines),
            None => {}
        }
        if refresh_backtrack {
            self.apply_backtrack_selection_internal(self.backtrack.nth_user_message);
        }
        if redraw {
            tui.frame_requester().schedule_frame();
        }
        result
    }

    pub(super) fn apply_stream_event(&mut self, tui: &mut tui::Tui, event: AppEvent) -> Result<()> {
        let cwd = self.config.cwd.clone();
        let outcome = self.update_history(tui, |view, output| {
            view.apply_stream_event(output, event, &cwd)
        });
        self.finish_stream_reflow(tui, outcome.reflow)?;
        if outcome.finalizes {
            tui.mark_pending_history_finalized();
            self.chat_widget.note_stream_consolidation_completed();
            self.insert_pending_usage_output_after_stream_shutdown(tui);
        }
        Ok(())
    }

    pub(super) fn finish_stream_reflow(
        &mut self,
        tui: &mut tui::Tui,
        reflow: Option<ConsolidationScrollbackReflow>,
    ) -> Result<()> {
        match reflow {
            Some(ConsolidationScrollbackReflow::Preserve) => {
                self.transcript_reflow.clear_stream_flags();
                tui.frame_requester().schedule_frame();
                Ok(())
            }
            Some(ConsolidationScrollbackReflow::IfResizeReflowRan) => {
                self.maybe_finish_stream_reflow(tui)
            }
            Some(
                ConsolidationScrollbackReflow::Required
                | ConsolidationScrollbackReflow::VerifyTableRows,
            ) => self.finish_required_stream_reflow(tui),
            None => Ok(()),
        }
    }
}

fn belongs_to_reply(cell: &dyn HistoryCell, item: &(String, String)) -> bool {
    cell.as_any()
        .downcast_ref::<AgentMarkdownCell>()
        .is_some_and(|cell| cell.interrupted_item.as_ref() == Some(item))
        || cell
            .as_any()
            .downcast_ref::<history_cell::PendingAgentMessageCell>()
            .is_some_and(|cell| &cell.0 == item)
}

impl ThreadView {
    fn refresh_after_fragment_removal(&mut self, output: &mut HistoryOutput<'_>) {
        self.native_history.retain(&self.transcript_cells);
        self.transcript_view.restart_search();
        self.transcript_view
            .history_loaded(&self.transcript_cells, 0..0);
        if let Some(Overlay::Transcript(overlay)) = &mut output.overlay {
            overlay.replace_cells(self.transcript_cells.clone());
        }
        output.redraw = true;
    }

    fn reconcile_reply_copy(&mut self, item: &(String, String)) {
        let previous = self.transcript_cells.iter().rev().find(|cell| {
            (cell.as_any().is::<AgentMarkdownCell>() && !cell.raw_lines().is_empty())
                || cell.as_any().is::<history_cell::ProposedPlanCell>()
        });
        self.chat_widget
            .reconcile_corrected_cloud_copy(item, previous.map(AsRef::as_ref));
    }

    pub(super) fn consolidate_history_range(
        &mut self,
        output: &mut HistoryOutput<'_>,
        range: std::ops::Range<usize>,
        replacement: &Arc<dyn HistoryCell>,
    ) {
        self.native_history
            .consolidate(&self.transcript_cells[range.clone()], replacement);
        if output.native_width.is_some() {
            self.transcript_view
                .replace_range(&self.transcript_cells, range, replacement);
        } else {
            self.transcript_view
                .replace_group(&self.transcript_cells, range, replacement);
        }
        output.redraw =
            output.native_width.is_none() || matches!(output.overlay, Some(Overlay::Transcript(_)));
    }

    pub(super) fn apply_stream_event(
        &mut self,
        output: &mut HistoryOutput<'_>,
        event: AppEvent,
        cwd: &Path,
    ) -> StreamOutcome {
        let reflow = match event {
            AppEvent::ConsolidateAgentMessage {
                emitted_cells,
                phase,
                interrupted_item,
                completed_item_id,
                file_environment,
                source,
                copy_source,
                cwd,
                inline_visualization_context,
                scrollback_reflow,
                deferred_history_cell,
            } => {
                let mut cell = AgentMarkdownCell::new_with_inline_visualizations(
                    source,
                    &cwd,
                    inline_visualization_context,
                )
                .with_copy_source(copy_source)
                .with_completed_item(completed_item_id, file_environment);
                cell.interrupted_item = interrupted_item;
                cell.phase = phase;
                self.consolidate_agent_message(
                    output,
                    cell,
                    emitted_cells,
                    scrollback_reflow,
                    deferred_history_cell,
                )
            }
            AppEvent::ConsolidateProposedPlan(plan) => {
                let (range, fragments) = self
                    .group_stream_fragments::<history_cell::ProposedPlanStreamCell>(
                        output,
                        plan.emitted_cells,
                        |cell| cell.as_any().is::<history_cell::ProposedPlanCell>(),
                    );
                let start = range.start;
                let end = start + fragments;
                let consolidated: Arc<dyn HistoryCell> =
                    Arc::new(history_cell::new_proposed_plan(plan.source, cwd));
                if start < end {
                    self.consolidate_history_range(output, start..end, &consolidated);
                    if let Some(Overlay::Transcript(overlay)) = &mut output.overlay {
                        overlay.regroup_stream(
                            start,
                            &self.transcript_cells[range],
                            fragments,
                            consolidated.clone(),
                        );
                    }
                    self.transcript_cells.splice(start..end, [consolidated]);
                    Some(ConsolidationScrollbackReflow::Required)
                } else {
                    self.append_history_cell(output, consolidated);
                    Some(ConsolidationScrollbackReflow::IfResizeReflowRan)
                }
            }
            AppEvent::DiscardCloudFragment {
                item,
                before_item,
                emitted_cells,
            } => {
                // A steer or newer answer may be visible before the first line
                // was committed. Reserve the earliest position across all pieces.
                let pending: Arc<dyn HistoryCell> =
                    Arc::new(history_cell::PendingAgentMessageCell(item.clone()));
                let mut slot = self.transcript_cells.len();
                let mut remaining = emitted_cells.unwrap_or_default();
                for (index, cell) in self.transcript_cells.iter_mut().enumerate().rev() {
                    if remaining > 0 && cell.as_any().is::<history_cell::AgentMessageCell>() {
                        remaining = if cell.is_stream_continuation() {
                            remaining - 1
                        } else {
                            0
                        };
                    } else if !belongs_to_reply(cell.as_ref(), &item) {
                        if let Some(next) = before_item.as_deref() {
                            let row = cell.as_any();
                            let id = row
                                .downcast_ref::<history_cell::UserHistoryCell>()
                                .and_then(history_cell::UserHistoryCell::cloud_prompt_id)
                                .or_else(|| {
                                    row.downcast_ref::<AgentMarkdownCell>()?
                                        .completed_item_id
                                        .as_deref()
                                });
                            if id == Some(next) {
                                slot = index;
                            }
                        }
                        continue;
                    }
                    *cell = Arc::clone(&pending);
                    slot = index;
                }
                self.transcript_cells
                    .retain(|cell| !Arc::ptr_eq(cell, &pending));
                self.transcript_cells.insert(slot, pending);
                self.refresh_after_fragment_removal(output);
                self.reconcile_reply_copy(&item);
                if emitted_cells.is_some() {
                    self.native_history.streamed_width = None;
                }
                return StreamOutcome {
                    reflow: emitted_cells.map(|_| ConsolidationScrollbackReflow::Preserve),
                    finalizes: emitted_cells.is_some(),
                };
            }
            AppEvent::CorrectFlushedAgentMessage {
                item,
                cell,
                preserve_scrollback,
            } => {
                let belongs_to_item =
                    |cell: &Arc<dyn HistoryCell>| belongs_to_reply(cell.as_ref(), &item);
                let hidden = cell.copy_source() == Some("");
                let Some(index) = self.transcript_cells.iter().position(belongs_to_item) else {
                    if !hidden {
                        self.insert_history_cell(output, Box::new(cell));
                    }
                    return StreamOutcome::default();
                };
                // Replaying native scrollback would erase shell output from before Codex started.
                let passive = preserve_scrollback && output.native_width.is_some();
                let old = &self.transcript_cells[index];
                if passive
                    && !hidden
                    && !self.native_history.contains(old)
                    && let Some(width) = output.native_width
                {
                    let mode = self.chat_widget.history_render_mode();
                    // A disconnect can split a line or a Markdown span. Compare
                    // the fragments as printed, including their paragraph breaks.
                    let mut before = Vec::new();
                    for fragment in self.transcript_cells[index..]
                        .iter()
                        .filter(|c| belongs_to_item(c))
                        .flat_map(|c| self.native_history.take_printed_sources(c))
                    {
                        let mut rows = fragment.scrollback_lines(width, mode);
                        if !before.is_empty()
                            && !rows.is_empty()
                            && !fragment.is_stream_continuation()
                        {
                            before.push(crate::terminal_hyperlinks::HyperlinkLine::new(
                                Default::default(),
                            ));
                            // The separate fragment printed with its own reply marker.
                            if let Some(marker) = rows[0].line.spans.first_mut()
                                && marker.content == "• "
                            {
                                *marker = "  ".into();
                            }
                        }
                        before.extend(rows);
                    }
                    let after = cell.scrollback_lines(width, mode);
                    let interior = self.transcript_cells[index + 1..].iter().any(|later| {
                        !belongs_to_item(later)
                            && !self.native_history.contains(later)
                            && (later.as_any().is::<history_cell::UserHistoryCell>()
                                || later.as_any().is::<history_cell::AgentMarkdownCell>()
                                || later.as_any().is::<history_cell::AgentMessageCell>())
                    });
                    if interior && before != after {
                        output.print = Some(HistoryPrint::TranscriptHint);
                    } else if let Some(tail) = after.strip_prefix(before.as_slice()) {
                        output.print = Some(HistoryPrint::Lines(tail.to_vec()));
                    } else {
                        output.print = Some(HistoryPrint::Lines(
                            self.display_lines_for_history_insert(&cell, width),
                        ));
                    }
                }
                // Remove a hidden reply entirely; otherwise retain its original position.
                let remove_from = index + usize::from(!hidden);
                if self
                    .transcript_cells
                    .extract_if(remove_from.., |cell| belongs_to_item(cell))
                    .count()
                    > 0
                {
                    self.refresh_after_fragment_removal(output);
                }
                let reflow = if hidden {
                    (!passive).then_some(ConsolidationScrollbackReflow::Required)
                } else {
                    let reflow = if passive {
                        ConsolidationScrollbackReflow::Preserve
                    } else {
                        ConsolidationScrollbackReflow::Required
                    };
                    self.replace_agent_message(
                        output,
                        index..index + 1,
                        /*fragments*/ 1,
                        cell,
                        reflow,
                    )
                };
                if !preserve_scrollback || hidden {
                    self.reconcile_reply_copy(&item);
                }
                return StreamOutcome {
                    reflow,
                    finalizes: false,
                };
            }
            _ => unreachable!("expected a stream history event"),
        };
        StreamOutcome {
            reflow,
            finalizes: true,
        }
    }
}
