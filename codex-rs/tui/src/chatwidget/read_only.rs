//! Frozen transcript views preserve drafts while their live attachment is unavailable.

use super::*;
use codex_app_server_protocol::ModelProviderError;

/// The blocked transcript notice currently replacing the composer.
#[derive(Clone, Copy)]
pub(super) enum BlockedThreadView<'a> {
    ProviderError(&'a ModelProviderError),
    ReadOnly(ReadOnlyThread),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadOnlyThread {
    ExternalWriter,
    Archived,
    Unarchived,
}

impl ReadOnlyThread {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::ExternalWriter => "Close it there and press R to continue here.",
            Self::Unarchived => "Check the conversation’s status before trying to resume it again.",
            Self::Archived => "Press U to unarchive this thread and continue here.",
        }
    }

    pub(super) fn action(self) -> (&'static str, &'static str) {
        match self {
            Self::ExternalWriter | Self::Unarchived => ("r", "retry"),
            Self::Archived => ("u", "unarchive"),
        }
    }
}

impl ChatWidget {
    pub(super) fn blocked_thread_view(&self) -> Option<BlockedThreadView<'_>> {
        self.provider_error
            .as_ref()
            .map(BlockedThreadView::ProviderError)
            .or_else(|| self.read_only_thread.map(BlockedThreadView::ReadOnly))
    }

    pub(super) fn blocked_thread_command_center_key(&self) -> Option<crate::key_hint::KeyBinding> {
        self.bottom_pane
            .agents_navigation_hint_for(|key| self.blocked_thread_command_center_key_pressed(key))
    }

    pub(crate) fn blocked_thread_command_center_key_pressed(&self, key: KeyEvent) -> bool {
        let Some(view) = self.blocked_thread_view() else {
            return false;
        };
        // Fixed recovery and exit actions run before configurable navigation.
        let reserved = match view {
            BlockedThreadView::ProviderError(_) => {
                key.modifiers.is_empty()
                    && (matches!(key.code, KeyCode::Esc | KeyCode::Char('n'))
                        || (key.code == KeyCode::Char('c') && self.rollout_path().is_some()))
            }
            BlockedThreadView::ReadOnly(reason) => match key.code {
                KeyCode::Char('c' | 'C') => {
                    key.modifiers.difference(KeyModifiers::SHIFT) == KeyModifiers::CONTROL
                }
                KeyCode::Char(ch) if KeyModifiers::SHIFT.contains(key.modifiers) => {
                    match ch.to_ascii_lowercase() {
                        'q' => true,
                        'f' => reason == ReadOnlyThread::ExternalWriter,
                        'u' => reason == ReadOnlyThread::Archived,
                        'r' => reason != ReadOnlyThread::Archived,
                        _ => false,
                    }
                }
                KeyCode::Esc => key.modifiers.is_empty(),
                _ => false,
            },
        };
        key.kind == KeyEventKind::Press && !reserved && self.agents_navigation_key_available(key)
    }

    #[cfg(test)]
    pub(crate) fn show_external_writer_thread(&mut self) {
        self.show_read_only_thread(ReadOnlyThread::ExternalWriter);
    }

    pub(crate) fn show_read_only_thread(&mut self, reason: ReadOnlyThread) {
        self.cancel_image_submission();
        self.blocks_direct_input = true;
        self.read_only_thread = Some(reason);
        self.input_queue.suppress_queue_autosend = true;
        self.set_initial_user_message_submit_suppressed(/*suppressed*/ true);
        if let Some(message) = self.initial_user_message.take() {
            self.restore_user_message_to_composer(message);
        }
        self.pause_unavailable_thread();
        if let Some(questions) = &mut self.bottom_pane.questions {
            questions.set_expanded(/*expanded*/ false);
        }
        if let Some(cell) = self.transcript.active_cell.as_mut() {
            if let Some(exec) = cell.as_any_mut().downcast_mut::<ExecCell>() {
                exec.freeze_snapshot();
            } else if let Some(tool) = cell.as_any_mut().downcast_mut::<McpToolCallCell>() {
                tool.freeze_snapshot();
            }
        }
        self.bottom_pane
            .set_composer_input_enabled(/*enabled*/ false, /*placeholder*/ None);
        self.request_redraw();
    }

    pub(crate) fn is_external_writer_view(&self) -> bool {
        self.read_only_thread == Some(ReadOnlyThread::ExternalWriter)
    }

    pub(crate) fn is_archived_view(&self) -> bool {
        self.read_only_thread == Some(ReadOnlyThread::Archived)
    }

    pub(crate) fn is_read_only_view(&self) -> bool {
        self.read_only_thread.is_some()
    }
}
