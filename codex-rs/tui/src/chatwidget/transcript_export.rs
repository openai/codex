//! Destination and filename prompts for on-demand transcript exports.

use super::*;
use crate::app_event::TranscriptExportDestination;
use crate::bottom_pane::popup_consts::picker_hint_line_for_keymap;

impl ChatWidget {
    pub(super) fn show_transcript_export_popup(&mut self) {
        self.show_selection_view(SelectionViewParams {
            header: Box::new(
                Paragraph::new(vec![
                    Line::from("Export conversation".bold()),
                    Line::from("Save the complete conversation as Markdown".dim()),
                ])
                .wrap(Wrap { trim: false }),
            ),
            footer_hint: Some(picker_hint_line_for_keymap(&self.bottom_pane.list_keymap())),
            items: vec![
                SelectionItem {
                    name: "Copy to clipboard".to_string(),
                    description: Some("Copy the complete Markdown transcript".to_string()),
                    is_disabled: cfg!(target_os = "android"),
                    actions: vec![Box::new(|tx| {
                        tx.send(AppEvent::ExportTranscript {
                            destination: TranscriptExportDestination::Clipboard,
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Save to file".to_string(),
                    description: Some("Choose a Markdown filename".to_string()),
                    actions: vec![Box::new(|tx| {
                        tx.send(AppEvent::OpenTranscriptExportFilePrompt {
                            alternative_to: None,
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

    pub(crate) fn show_transcript_export_conflict(&mut self, conflict: crate::app::ExportConflict) {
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
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Replace".to_string(),
                    is_disabled: !conflict.can_replace(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::ExportTranscript {
                            destination: TranscriptExportDestination::ReplaceFile(conflict.clone()),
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

    pub(crate) fn show_transcript_export_file_prompt(&mut self) {
        let filename = self.thread_id().map_or_else(
            || "codex-session.md".to_string(),
            |thread_id| format!("codex-session-{thread_id}.md"),
        );
        self.prompt_for_export_filename(filename);
    }

    pub(crate) fn show_transcript_checkpoint_prompt(&mut self, path: &Path) {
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
        self.prompt_for_export_filename(filename);
    }

    fn prompt_for_export_filename(&mut self, filename: String) {
        let tx = self.app_event_tx.clone();
        let view = CustomPromptView::new(
            "Save conversation".to_string(),
            "Type a filename and press Enter".to_string(),
            filename,
            /*context_label*/ None,
            Box::new(move |filename| {
                tx.send(AppEvent::ExportTranscript {
                    destination: TranscriptExportDestination::File(PathBuf::from(filename)),
                });
            }),
        );
        self.bottom_pane.show_text_prompt(view);
        self.request_redraw();
    }
}
