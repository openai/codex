//! Route queued server updates and widget callbacks to the selected presentation.
//! Reopening a thread creates a new widget lifetime, even for the same native ID.

use super::thread_views::ThreadView;
use super::view_history::HistoryOutput;
use super::*;

impl App {
    pub(super) fn deliver_view_event(&mut self, thread_id: ThreadId, event: ThreadBufferedEvent) {
        if self.active_thread_id() == Some(thread_id) {
            self.ensure_thread_channel(thread_id)
                .pending_events
                .push_back(event);
        }
    }

    pub(super) fn request_follow_transcript(&self) {
        self.chat_widget
            .event_sender()
            .send(AppEvent::FollowTranscript);
    }

    /// Unwrap before app-wide dispatch, including the outer loop's backend picker.
    /// Events addressed to a retired widget cannot act on its replacement.
    pub(super) fn route_thread_view_event(
        &mut self,
        tui: &tui::Tui,
        server: &AppServerSession,
        event: AppEvent,
    ) -> Option<AppEvent> {
        let AppEvent::ThreadViewEvent { view_id, mut event } = event else {
            return Some(event);
        };
        if self.chat_widget.view_id() == &view_id {
            if let AppEvent::CodexOp(AppCommand::UserTurn {
                client_user_message_id,
                ..
            }) = &*event
                && !self
                    .chat_widget
                    .accept_user_turn_dispatch(client_user_message_id)
            {
                return None;
            }
            return Some(*event);
        }
        // These events address persistent stores independently of the displayed backend.
        if matches!(
            &*event,
            AppEvent::AppendMessageHistoryEntry { .. }
                | AppEvent::LookupMessageHistoryEntry { .. }
                | AppEvent::LookupMessageHistoryBatch { .. }
                | AppEvent::Dot(crate::dot::Event::Send { .. })
        ) || (event.has_independent_destination()
            && view_id
                .backend_id
                .is_none_or(|id| id == server.backend_id()))
        {
            return Some(*event);
        }
        let key = view_id.parked_key()?;
        if self
            .thread_views
            .get_including_voice_mut(key, &mut self.background_voice)?
            .chat_widget
            .view_id()
            != &view_id
        {
            return None;
        }
        if let AppEvent::InsertHistoryCell(cell) = &mut *event
            && key.backend_id == server.backend_id()
        {
            self.prepare_collab_history(server, cell.as_mut());
            self.link_viewed_image(cell.as_mut());
        }
        self.thread_views
            .get_including_voice_mut(key, &mut self.background_voice)?
            .apply_background_event(tui, *event);
        None
    }
}

impl AppEvent {
    /// These consumers already route by origin (or own a terminal-wide resource).
    fn has_independent_destination(&self) -> bool {
        self.is_allowed_from_parked_voice()
            || matches!(
                self,
                AppEvent::SubmitThreadOp { .. }
                    | AppEvent::UserVerificationApproved { .. }
                    | AppEvent::RealtimeCallCreated { .. }
            )
    }
}

impl ThreadView {
    fn apply_background_event(&mut self, tui: &tui::Tui, event: AppEvent) {
        let mut output = HistoryOutput::for_view(tui, self);
        match event {
            AppEvent::InsertHistoryCell(cell) => self.insert_history_cell(&mut output, cell),
            AppEvent::InsertRecoveredHistoryCell { cell, order } => {
                self.insert_recovered_history_cell(&mut output, cell, &order);
            }
            AppEvent::CompleteBackgroundCommand(cell) => {
                self.complete_background_command(&mut output, cell);
            }
            AppEvent::ConsolidateAgentMessage { .. }
            | AppEvent::ConsolidateProposedPlan(_)
            | AppEvent::CorrectFlushedAgentMessage { .. } => {
                let cwd = self.chat_widget.config_ref().cwd.clone();
                if self.apply_stream_event(&mut output, event, &cwd).finalizes {
                    self.chat_widget.note_stream_consolidation_completed();
                    self.chat_widget
                        .request_pending_usage_output_insertion_after_stream_shutdown();
                }
            }
            AppEvent::FollowTranscript => self.transcript_view.jump_to_latest(),
            AppEvent::StatusLineBranchUpdated { cwd, branch } => {
                self.chat_widget.set_status_line_branch(cwd, branch);
            }
            AppEvent::StatusLineGitSummaryUpdated { task, summary } => {
                self.chat_widget.set_status_line_git_summary(task, summary);
            }
            AppEvent::StatusLineWorkspaceHeadlineUpdated { request_id, result } => {
                self.chat_widget
                    .set_status_line_workspace_headline(request_id, result);
            }
            AppEvent::BackgroundTerminalsLoaded {
                request_id,
                terminals,
            } => {
                self.chat_widget
                    .restore_background_terminals(request_id, terminals);
            }
            AppEvent::ThreadUsageLoaded {
                thread_id,
                request_id,
                result,
            } => {
                self.chat_widget
                    .finish_thread_usage_refresh(thread_id, request_id, result);
            }
            _ => return,
        }
        self.chat_widget.request_redraw();
    }
}
