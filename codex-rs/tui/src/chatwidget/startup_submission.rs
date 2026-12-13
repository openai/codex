//! Carry one startup submission intent across draft handoff without consuming editable text early.
//!
//! Confirmation applies to the visible draft only. Editing, cancellation, or an uncertain disconnect
//! removes the intent; a refused initial start can preserve it while reconnecting. Normal submission
//! parsing runs once the session and protected-input gates are ready.
//! Cloud sends only to the adopted destination. Esc or Ctrl+C unfreezes the draft and cancels.

use super::*;
use crate::backend_id::ThreadKey;
use crate::bottom_pane::CommandPrefixHandling;
use crate::bottom_pane::ComposerDraftSnapshot;

#[derive(Clone, Copy, Debug, PartialEq)]
enum SubmissionTarget {
    Startup,
    Connecting,
    Cloud(ThreadKey),
    CloudTask(ThreadKey),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct StartupSubmission {
    draft: ComposerDraftSnapshot,
    target: SubmissionTarget,
}

impl ChatWidget {
    /// Keep recovery current while startup still owns an unsent, handed-off draft.
    pub(super) fn refresh_startup_recovery(&self) {
        crate::startup_recovery::refresh_after_handoff(|| {
            self.bottom_pane.composer_recovery_snapshot()
        });
    }

    /// Restore startup text first, then submit its confirmed contents once the session is ready.
    pub(crate) fn restore_startup_input_when_ready(
        &mut self,
        pending_draft: &mut Option<ComposerDraftSnapshot>,
        pending_submission: &mut bool,
    ) {
        let had_draft = pending_draft.is_some();
        let destination_has_content = !self.bottom_pane.composer_is_empty()
            || !self.bottom_pane.composer_pending_pastes().is_empty();
        self.restore_startup_draft_when_ready(pending_draft);
        if self.blocks_direct_input {
            *pending_submission = false;
            self.cancel_startup_submission();
            return;
        }
        if had_draft
            && pending_draft.is_none()
            && std::mem::take(pending_submission)
            && !destination_has_content
        {
            self.input_queue.startup_submission = Some(StartupSubmission {
                draft: self.bottom_pane.composer_draft_snapshot(),
                target: SubmissionTarget::Startup,
            });
            self.show_startup_submission_hint();
        }
        let task = self.has_cloud_task_submission();
        let waiting = self.cloud_connection_pending() || (task && self.thread_stream_disconnected);
        let blocked = !waiting && (self.read_only_history || self.is_read_only_view());
        if task && (self.cloud_task_login.strong_count() == 0 || blocked) {
            self.cancel_startup_submission();
            return;
        }
        if waiting {
            return;
        }
        if let Some(pending) = &self.input_queue.startup_submission {
            match pending.target {
                SubmissionTarget::Startup => {}
                SubmissionTarget::Cloud(key) | SubmissionTarget::CloudTask(key)
                    if self.view_id().backend_id == Some(key.backend_id)
                        && self.thread_id == Some(key.thread_id) => {}
                SubmissionTarget::Connecting
                | SubmissionTarget::Cloud(_)
                | SubmissionTarget::CloudTask(_) => return,
            }
        }
        if pending_draft.is_some()
            || !self.is_session_configured()
            || self
                .effective_collaboration_mode()
                .model()
                .trim()
                .is_empty()
            || !self.bottom_pane.composer_input_enabled()
            || self.startup_submission_has_protected_input()
            || self.is_plan_streaming_in_tui()
            || (self.is_user_turn_pending_or_running() && !task)
            || (task && self.input_queue.user_turn_pending_start)
            || self.input_queue.submissions_paused()
            || self.input_queue.rate_limit_recovery_pending
            || self.input_queue.recovered_queue
            || self.input_queue.has_unconfirmed_messages()
        {
            return;
        }
        #[cfg(any(target_os = "windows", test))]
        if self.windows_sandbox_host == crate::app::WindowsSandboxHost::Local
            && self.elevated_windows_sandbox_setup_required()
        {
            return;
        }
        let Some(confirmed) = self.input_queue.startup_submission.take() else {
            crate::startup_recovery::clear();
            return;
        };
        self.bottom_pane.set_footer_hint_override(/*items*/ None);
        let should_queue = confirmed.target == SubmissionTarget::Startup;
        let confirmed = confirmed.draft;
        let current = self.bottom_pane.composer_draft_snapshot();
        let no_shell = CommandPrefixHandling::NO_SHELL;
        if current.text != confirmed.text
            || current.command_prefix.unwrap_or(no_shell)
                != confirmed.command_prefix.unwrap_or(no_shell)
            || current.text_elements != confirmed.text_elements
            || current.local_images != confirmed.local_images
            || current.remote_image_urls != confirmed.remote_image_urls
            || current.mention_bindings != confirmed.mention_bindings
            || current.pending_pastes != confirmed.pending_pastes
        {
            return;
        }
        let result = self.bottom_pane.prepare_startup_submission(should_queue);
        crate::startup_recovery::submitted(&result);
        self.handle_composer_input_result(result, /*had_modal_or_popup*/ false);
    }

    /// Cancel only the intent; the editor keeps the complete draft for editing or recovery.
    pub(crate) fn cancel_startup_submission(&mut self) {
        if self.input_queue.startup_submission.take().is_some() {
            self.bottom_pane.set_footer_hint_override(/*items*/ None);
            self.refresh_startup_recovery();
        }
    }

    pub(crate) fn handle_startup_submission_key(&mut self, key: KeyEvent) -> bool {
        if self.input_queue.startup_submission.is_none()
            || !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            return false;
        }
        if self.has_cloud_task_submission() && self.bottom_pane.is_startup_cursor_key(key) {
            return false;
        }
        if self.cloud_submission_freezes_composer() {
            if key.code == KeyCode::Esc || key_hint::ctrl(KeyCode::Char('c')).is_press(key) {
                self.cancel_startup_submission();
            }
            return true;
        }
        if self.startup_submission_has_protected_input() {
            return false;
        }
        if self.bottom_pane.is_startup_submit_key(key) {
            return true;
        }
        if key.code == KeyCode::Esc {
            self.cancel_startup_submission();
            return true;
        }
        if !self.bottom_pane.is_startup_cursor_key(key) {
            self.cancel_startup_submission();
        }
        false
    }

    pub(crate) fn has_cloud_task_submission(&self) -> bool {
        self.input_queue
            .startup_submission
            .as_ref()
            .is_some_and(|s| matches!(s.target, SubmissionTarget::CloudTask(_)))
    }

    pub(crate) fn cloud_submission_pending(&self) -> bool {
        let pending = self.input_queue.startup_submission.as_ref();
        pending.is_some_and(|draft| draft.target != SubmissionTarget::Startup)
    }

    /// Remove navigation's intent before the outgoing widget can be parked or reused.
    pub(crate) fn take_cloud_handoff_confirmation(&mut self) -> Option<ComposerDraftSnapshot> {
        let submission = &mut self.input_queue.startup_submission;
        let pending = submission.take_if(|draft| draft.target == SubmissionTarget::Connecting)?;
        self.bottom_pane.set_footer_hint_override(/*items*/ None);
        Some(pending.draft)
    }

    pub(super) fn cloud_submission_freezes_composer(&self) -> bool {
        self.cloud_submission_pending() && self.bottom_pane.completion_can_yield_focus()
    }

    /// Keep the original confirmation even if the destination contains additional input.
    pub(crate) fn confirm_cloud_draft(&mut self, draft: ComposerDraftSnapshot) {
        self.input_queue.startup_submission = Some(StartupSubmission {
            draft,
            target: match (self.pending_cloud_thread, self.view_id().backend_id) {
                (Some(id), Some(owner)) => SubmissionTarget::CloudTask(owner.thread(id)),
                _ => SubmissionTarget::Connecting,
            },
        });
        self.show_startup_submission_hint();
    }

    pub(crate) fn bind_cloud_submission_destination(&mut self, key: ThreadKey) {
        if let Some(pending) = &mut self.input_queue.startup_submission
            && pending.target == SubmissionTarget::Connecting
        {
            pending.target = SubmissionTarget::Cloud(key);
        }
    }

    pub(super) fn show_startup_submission_hint(&mut self) {
        let (label, cancel) = if self.cloud_submission_pending() {
            ("Queued for Cloud", "edit/cancel")
        } else {
            ("Waiting for startup", "cancel")
        };
        self.bottom_pane.set_footer_hint_override(Some(vec![
            (label.into(), String::new()),
            ("esc".into(), cancel.into()),
        ]));
    }

    pub(super) fn startup_submission_has_protected_input(&self) -> bool {
        self.has_active_view()
            || self
                .bottom_pane
                .questions
                .as_ref()
                .is_some_and(|q| q.expanded)
            || self.has_pending_protected_request()
    }
}
