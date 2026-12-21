//! Dispatch widget key actions in order and apply clipboard completions to their selection owner.

use super::*;
use crate::chatwidget::KeyEventAction;
use crate::clipboard_copy::CopyFormat;
use crate::clipboard_copy::worker::PasteSource;
use crate::clipboard_paste::PasteImageError;
use crate::keymap::KeymapContext;

impl App {
    pub(super) fn handle_widget_key_action(&mut self, tui: &mut tui::Tui, action: KeyEventAction) {
        match action {
            KeyEventAction::None => {}
            KeyEventAction::DotSubmitted => {
                if self.dot_composer_focused() {
                    self.close_dot_exchange(tui);
                    self.transcript_view.jump_to_latest();
                }
            }
            KeyEventAction::CopyLastResponse(text) => {
                let result = tui
                    .clipboard
                    .copy(text, CopyFormat::Markdown, tui.frame_requester());
                self.chat_widget.show_copy_result("last message", result);
            }
            KeyEventAction::PasteImage {
                text_fallback,
                context,
            } => {
                let implicit = context == ClipboardPasteContext::EmptyPaste;
                if implicit {
                    let contexts = self.key_chord_contexts(tui);
                    if !contexts.contains(KeymapContext::Composer)
                        || self.reconnect.offline
                        || self.overlay.is_some()
                        || !tui.is_terminal_focused()
                        || !crate::terminal_capabilities::direct_clipboard_session()
                    {
                        return;
                    }
                }
                if text_fallback.is_some()
                    && self
                        .right_click_paste_target(tui, PasteSource::Clipboard, text_fallback)
                        .is_none()
                {
                    return;
                }
                // Do not read while the clipboard worker owns a copy or text paste.
                if tui.clipboard.is_busy() || self.pending_right_click_paste.is_some() {
                    if implicit {
                        return;
                    }
                    self.chat_widget
                        .add_info_message("Clipboard busy; try again".into(), /*hint*/ None);
                } else if implicit || crate::terminal_capabilities::needs_image_paste_worker() {
                    self.chat_widget
                        .start_image_paste(context, |frames| tui.clipboard.images.start(frames));
                } else {
                    match self.chat_widget.paste_image(context, text_fallback) {
                        Ok(()) => {}
                        Err(err) if text_fallback.is_some() && err.allows_text_fallback() => {
                            let image_error = matches!(err, PasteImageError::ImageReadFailed(_))
                                .then(|| format!("Failed to paste image: {err}"));
                            self.start_clipboard_text_paste(
                                tui,
                                PasteSource::Clipboard,
                                text_fallback,
                                image_error,
                            );
                        }
                        Err(err) => {
                            tracing::warn!("failed to paste image: {err}");
                            self.chat_widget
                                .add_error_message(format!("Failed to paste image: {err}"));
                        }
                    }
                }
            }
        }
    }

    pub(super) fn finish_clipboard(&mut self, tui: &mut tui::Tui, event: &TuiEvent) {
        let composer_open = self.overlay.is_none();
        self.chat_widget.finish_image_paste(event, composer_open);
        let current = tui.is_owned_screen() && composer_open;
        let composer_visible = current;
        let composer_visible = composer_visible || self.dot_composer_focused();
        if let Some(completion) = tui.clipboard.poll() {
            let passive = self
                .conversation_frame
                .side_pane()
                .map(|panes| self.thread_view_key(panes.passive_thread));
            let selected = self.thread_views.current_key();
            let mut follow_selected = false;
            for (key, thread) in self
                .thread_views
                .iter_including_voice_mut(&mut self.background_voice)
            {
                let focused = key == selected;
                if let Some(characters) = thread
                    .chat_widget
                    .finish_clipboard(completion, focused && composer_visible)
                {
                    thread
                        .transcript_view
                        .show_copy_feedback(&completion.1, characters);
                }
                let mut selection = thread.chat_widget.rendered_selection.borrow_mut();
                let crate::rendered_selection::RenderedSelection { view, cells, .. } =
                    &mut *selection;
                view.finish_copy(cells, completion, current && focused);
                let visible = current && (focused || key == passive);
                let follow = thread.transcript_view.finish_copy(
                    &thread.transcript_cells,
                    completion,
                    visible,
                ) == Some(true);
                if focused {
                    follow_selected = follow;
                } else {
                    thread.backtrack.finish_pending_select_exit_key(
                        completion.0,
                        /*select_mode_closed*/ false,
                    );
                    if follow {
                        thread.transcript_view.finish_select_copy();
                    }
                }
            }
            let parent = self.sidebar_parent();
            let panel_visible = current && self.conversation_frame.panel_area().is_some();
            for (owner, pane) in &mut self.threads.sidebars {
                pane.finish_document_copy(completion, panel_visible && parent == *owner);
            }
            let pending_exit_key = if current {
                self.backtrack
                    .finish_pending_select_exit_key(completion.0, /*select_mode_closed*/ true)
            } else {
                None
            };
            if follow_selected {
                if self.backtrack.overlay_preview_active {
                    self.close_transcript_overlay(tui);
                }
                self.transcript_view.finish_select_copy();
                self.backtrack.select_exit_key = pending_exit_key;
            }
        }
        let reset = matches!(event, TuiEvent::FocusLost | TuiEvent::Resume);
        if !composer_visible || reset {
            self.chat_widget.cancel_composer_primary();
        }
        if !current || reset {
            for (_, thread) in self
                .thread_views
                .iter_including_voice_mut(&mut self.background_voice)
            {
                thread.transcript_view.cancel_primary();
                thread
                    .chat_widget
                    .rendered_selection
                    .borrow_mut()
                    .view
                    .cancel_primary();
            }
            for pane in self.threads.sidebars.values_mut() {
                pane.cancel_hidden_document_primary(/*visible*/ false);
            }
        }
    }
}
