//! Destination and filename prompts for on-demand transcript exports.

use super::*;
use crate::app_event::TranscriptExportDestination;
use crate::bottom_pane::popup_consts::picker_hint_line_for_keymap;

const LOADED_ONLY_WARNING: &str = "Save loaded messages only. Older pages may be missing.";

impl ChatWidget {
    /// Capture the loaded transcript without flushing the live stream or waiting
    /// for paginated history while the user may need to answer an approval.
    pub(crate) fn live_export_snapshot(
        &self,
        cells: &[Arc<dyn HistoryCell>],
    ) -> Vec<Arc<dyn HistoryCell>> {
        // A steer or notice can separate rows of the same unfinished answer.
        let answers = self
            .stream_controller
            .as_ref()
            .map_or(0, StreamController::emitted_cells);
        let plans = self
            .plan_stream_controller
            .as_ref()
            .map_or(0, PlanStreamController::emitted_cells);
        let fragment = |cell: &Arc<dyn HistoryCell>| {
            let cell = cell.as_any();
            answers > 0 && cell.is::<history_cell::AgentMessageCell>()
                || plans > 0 && cell.is::<history_cell::ProposedPlanStreamCell>()
        };
        let first = (0..cells.len())
            .rev()
            .filter(|&i| fragment(&cells[i]))
            .take(answers + plans)
            .last()
            .unwrap_or(cells.len());
        let (prior, streamed) = cells.split_at(first);
        let mut snapshot = prior.to_vec();
        if let Some(controller) = &self.stream_controller {
            let source = controller.source_snapshot();
            let parsed = parse_assistant_markdown(&source, &self.config.cwd);
            snapshot.push(Arc::new(
                history_cell::AgentMarkdownCell::new_with_inline_visualizations(
                    parsed.visible_markdown,
                    &self.config.cwd,
                    /*inline_visualization_context*/ None,
                ),
            ));
        }
        if self.plan_stream_controller.is_some() {
            snapshot.push(Arc::new(history_cell::new_proposed_plan(
                self.transcript.plan_delta_buffer.clone(),
                &self.config.cwd,
            )));
        }
        snapshot.extend(streamed.iter().filter(|cell| !fragment(cell)).cloned());
        if !self.active_cell_is_stream_tail()
            && let Some(active) = &self.transcript.active_cell
        {
            snapshot.push(Arc::new(PlainHistoryCell::new(active.raw_lines())));
        }
        snapshot
    }

    pub(super) fn show_transcript_export_popup(&mut self) {
        let loaded_only = self.is_user_turn_pending_or_running();
        let (description, copy) = if loaded_only {
            (LOADED_ONLY_WARNING, "Copy the loaded Markdown transcript")
        } else {
            (
                "Save the complete conversation as Markdown",
                "Copy the complete Markdown transcript",
            )
        };
        self.show_selection_view(SelectionViewParams {
            header: Box::new(
                Paragraph::new(vec![
                    Line::from("Export conversation".bold()),
                    Line::from(description.dim()),
                ])
                .wrap(Wrap { trim: false }),
            ),
            footer_hint: Some(picker_hint_line_for_keymap(&self.bottom_pane.list_keymap())),
            items: vec![
                SelectionItem {
                    name: "Copy to clipboard".to_string(),
                    description: Some(copy.to_string()),
                    is_disabled: cfg!(target_os = "android"),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::ExportTranscript {
                            destination: TranscriptExportDestination::Clipboard,
                            loaded_only,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Save to file".to_string(),
                    description: Some("Choose a Markdown filename".to_string()),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::OpenTranscriptExportFilePrompt {
                            alternative_to: None,
                            loaded_only,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::picker()
        });
        self.defer_input_until_settings_applied();
        self.request_redraw();
    }

    pub(crate) fn show_transcript_export_conflict(
        &mut self,
        conflict: crate::app::ExportConflict,
        loaded_only: bool,
    ) {
        let alternative_to = conflict.path.clone();
        self.show_selection_view(SelectionViewParams {
            title: Some("File already exists".to_string()),
            subtitle: Some(conflict.path.display().to_string()),
            footer_hint: Some(picker_hint_line_for_keymap(&self.bottom_pane.list_keymap())),
            items: vec![
                SelectionItem {
                    name: "Choose another name".to_string(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::OpenTranscriptExportFilePrompt {
                            alternative_to: Some(alternative_to.clone()),
                            loaded_only,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Replace".to_string(),
                    description: loaded_only.then(|| LOADED_ONLY_WARNING.to_string()),
                    is_disabled: !conflict.can_replace(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::ExportTranscript {
                            destination: TranscriptExportDestination::ReplaceFile(conflict.clone()),
                            loaded_only,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Cancel".to_string(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::picker()
        });
        self.request_redraw();
    }

    pub(crate) fn show_transcript_export_file_prompt(&mut self, loaded_only: bool) {
        let filename = self.thread_id().map_or_else(
            || "codex-session.md".to_string(),
            |thread_id| format!("codex-session-{thread_id}.md"),
        );
        self.prompt_for_export_filename(filename, loaded_only);
    }

    pub(crate) fn show_transcript_checkpoint_prompt(&mut self, path: &Path, loaded_only: bool) {
        let stem = path.file_stem().unwrap_or_default();
        let mut suffix = 2;
        let filename = loop {
            let mut name = stem.to_os_string();
            name.push(format!("-{suffix}"));
            if let Some(extension) = path.extension() {
                name.push(".");
                name.push(extension);
            }
            let candidate = path.with_file_name(name);
            if candidate.symlink_metadata().is_err() {
                break candidate.to_string_lossy().into_owned();
            }
            suffix += 1;
        };
        self.prompt_for_export_filename(filename, loaded_only);
    }

    fn prompt_for_export_filename(&mut self, filename: String, loaded_only: bool) {
        let tx = self.app_event_tx.clone();
        let view = CustomPromptView::new(
            "Save conversation".to_string(),
            "Type a filename and press Enter".to_string(),
            filename,
            /*context_label*/ None,
            Box::new(move |filename| {
                tx.send(AppEvent::ExportTranscript {
                    destination: TranscriptExportDestination::File(PathBuf::from(filename)),
                    loaded_only,
                });
            }),
        );
        self.bottom_pane.show_text_prompt(view);
        self.request_redraw();
    }
}
