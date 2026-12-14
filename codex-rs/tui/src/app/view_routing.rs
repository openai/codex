//! Keep a resident widget current while another thread owns the terminal.
//! App events emitted by a widget follow its lifetime, even across a rapid A → B → A.
//! A new subscription with the same native ID starts a fresh presentation.

use super::thread_views::ThreadView;
use super::view_history::HistoryOutput;
use super::*;
use crate::backend_id::ThreadKey;

impl App {
    pub(super) fn local_thread_event_store(
        &mut self,
        thread_id: ThreadId,
    ) -> Arc<Mutex<ThreadEventStore>> {
        self.thread_views
            .get(self.thread_view_key(thread_id))
            .and_then(ThreadView::event_store)
            .unwrap_or_else(|| Arc::clone(&self.ensure_thread_channel(thread_id).store))
    }

    pub(super) fn deliver_view_event(
        &mut self,
        thread_id: ThreadId,
        store: &Arc<Mutex<ThreadEventStore>>,
        event: ThreadBufferedEvent,
    ) {
        if self.active_thread_id() == Some(thread_id)
            && let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id)
            && Arc::ptr_eq(&channel.store, store)
        {
            channel.pending_events.push_back(event);
            return;
        }
        let Some(key) = self.inactive_view_key_from_store(thread_id, Some(store)) else {
            return;
        };
        let Some(view) = self.thread_views.get_mut(key) else {
            return;
        };
        match event {
            ThreadBufferedEvent::Notification(notification) => {
                self.cache_collab_receiver_threads_for_notification(&notification);
                self.handle_background_notification(key, *notification);
            }
            ThreadBufferedEvent::InterruptFailure(failure) => {
                failure.display(&mut view.chat_widget, /*replay*/ None);
            }
            ThreadBufferedEvent::HistoryEntryResponse(response) => {
                view.chat_widget.handle_history_entry_response(response);
            }
            ThreadBufferedEvent::FeedbackSubmission(feedback) => {
                view.handle_feedback_thread_event(feedback);
            }
            // Interactive requests are materialized on activation.
            ThreadBufferedEvent::Request(_) => {}
        }
    }

    pub(super) fn handle_background_notification(
        &mut self,
        key: ThreadKey,
        notification: ServerNotification,
    ) {
        if matches!(notification, ServerNotification::ThreadReverted(_)) {
            self.note_thread_stream_gap(key);
            return;
        }
        if matches!(notification, ServerNotification::ThreadRealtimeStarted(_)) {
            self.invalidate_thread_view(key);
            return;
        }
        if matches!(
            notification,
            ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadDeleted(_)
        ) {
            self.invalidate_thread_view(key);
            if let Some(peer) = self.thread_views.get_mut(key) {
                peer.chat_widget.finish_closed_turn();
            }
            return;
        }
        let Some(view) = self.thread_views.get_mut(key) else {
            return;
        };
        if let ServerNotification::TurnCompleted(event) = &notification {
            view.recap
                .note_turn_finished(&event.turn.status, Instant::now());
        }
        if view.chat_widget.apply_parked_notification(notification) {
            self.note_thread_stream_gap(key);
        }
    }

    pub(super) fn inactive_view_key(&self, thread_id: ThreadId) -> Option<ThreadKey> {
        self.inactive_view_key_from_store(
            thread_id,
            self.threads
                .thread_event_channels
                .get(&thread_id)
                .map(|channel| &channel.store),
        )
    }

    pub(super) fn inactive_view_key_from_store(
        &self,
        thread_id: ThreadId,
        store: Option<&Arc<Mutex<ThreadEventStore>>>,
    ) -> Option<ThreadKey> {
        let key = self.thread_view_key(thread_id);
        if Some(key) == self.thread_views.current_key() {
            return None;
        }
        let view = self.thread_views.get(key)?;
        let attached = store.is_some_and(|store| view.receives_from(store));
        let paired = self.side_pair_key(thread_id).is_some()
            && store.is_none_or(|store| {
                self.threads
                    .thread_event_channels
                    .get(&thread_id)
                    .is_some_and(|channel| Arc::ptr_eq(&channel.store, store))
            });
        (attached || paired).then_some(key)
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
        if let AppEvent::InsertHistoryCell(cell) = &mut *event {
            if key.backend_id == server.backend_id() {
                self.prepare_collab_history(server, cell.as_mut());
                self.link_viewed_image(cell.as_mut(), self.app_server_target.thread_params_mode());
            } else if let Some(view) = self.thread_views.get(key)
                && let Some(parked) = &view.parked
            {
                let origin = match parked {
                    ParkedView::Root(root) => root.target().thread_params_mode(),
                    ParkedView::Agent => view.chat_widget.thread_params_mode,
                };
                self.link_viewed_image(cell.as_mut(), origin);
            }
        }
        self.thread_views
            .get_including_voice_mut(key, &mut self.background_voice)?
            .apply_background_event(tui, *event);
        None
    }

    pub(super) fn pop_deferred_view_event(&mut self) -> Option<AppEvent> {
        let event = self.focus_updates.pop_front()?;
        Some(self.chat_widget.event_sender().scope_event(event))
    }

    /// Replay just the interactive requests still awaiting a reply. Pending requests
    /// continue to be surfaced by normal foreground routing while their owner is parked.
    pub(super) async fn resume_thread_view_events(&mut self) {
        let Some(id) = self.active_thread_id() else {
            return;
        };
        if !self.focus_updates.is_empty() && self.chat_widget.has_queued_follow_up_messages() {
            let hold = self.chat_widget.pause_input_for_resume_handoff();
            self.focus_updates
                .push_back(AppEvent::ResumeQueuedInput(hold));
        }
        if let Some(channel) = self.threads.thread_event_channels.get(&id) {
            let requests = {
                let store = channel.store.lock().await;
                if store.side_parent_pending_status().is_some() {
                    store.pending_replay_requests()
                } else {
                    Vec::new()
                }
            };
            for request in requests {
                self.handle_thread_event_now_recovering_file_changes(ThreadBufferedEvent::Request(
                    Box::new(request),
                ))
                .await;
            }
        }
        if !self.rate_limit_refresh_state.has_pending_recovery()
            && !self.chat_widget.schedule_backend_banner_fallback(id)
        {
            self.chat_widget.finish_rate_limit_recovery();
        }
        self.chat_widget.maybe_send_next_queued_input();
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
            AppEvent::CommitRealtimeTranscriptHistory => {
                for cell in self.chat_widget.take_realtime_transcript_history() {
                    self.insert_history_cell(&mut output, cell);
                }
            }
            AppEvent::InsertRecoveredHistoryCell { cell, order } => {
                self.insert_recovered_history_cell(&mut output, cell, &order);
            }
            AppEvent::CompleteBackgroundCommand(cell) => {
                self.complete_background_command(&mut output, cell);
            }
            AppEvent::McpServerNamesLoaded { request_id, names } => {
                self.chat_widget.on_mcp_server_names(request_id, names);
            }
            AppEvent::FetchMcpServerNames { request_id, .. } => {
                self.chat_widget
                    .on_mcp_server_names(request_id, /*names*/ None);
            }
            AppEvent::ConsolidateAgentMessage { .. }
            | AppEvent::ConsolidateProposedPlan(_)
            | AppEvent::DiscardCloudFragment { .. }
            | AppEvent::CorrectFlushedAgentMessage { .. } => {
                let cwd = self.chat_widget.config_ref().cwd.clone();
                if self.apply_stream_event(&mut output, event, &cwd).finalizes {
                    self.chat_widget.note_stream_consolidation_completed();
                    self.chat_widget
                        .request_pending_usage_output_insertion_after_stream_shutdown();
                }
            }
            AppEvent::StartCommitAnimation => self
                .chat_widget
                .run_commit_tick_with_scope(crate::streaming::commit_tick::CommitTickScope::Replay),
            AppEvent::StopCommitAnimation => self.commit_animation = None,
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
            AppEvent::ConfiguredPetLoaded {
                generation,
                pet_id,
                result,
            } => {
                self.chat_widget
                    .finish_configured_pet_load(generation, pet_id, result);
            }
            // A superseded load can finish after the current one. Check its
            // scope before coalescing so it cannot evict the valid completion.
            AppEvent::FetchModels { request_id }
            | AppEvent::ModelsLoaded { request_id, .. }
            | AppEvent::ApiKeyCompatModelsLoaded { request_id, .. }
                if !self.chat_widget.model_popup_request_is_current(request_id) =>
            {
                return;
            }
            AppEvent::FetchInstalledConnectorMentions { generation, .. }
            | AppEvent::InstalledConnectorMentionsLoaded { generation, .. }
            | AppEvent::FetchConnectorsList { generation, .. }
            | AppEvent::ConnectorsLoaded { generation, .. }
                if generation != self.chat_widget.connector_scope_generation() =>
            {
                return;
            }
            AppEvent::CloudAccountSkillsLoaded { request_id, .. }
                if self.chat_widget.pending_cloud_skills_refresh != Some(request_id) =>
            {
                return;
            }
            AppEvent::PluginMentionsLoaded {
                generation,
                request_id,
                ..
            } if generation != self.chat_widget.plugin_account_generation
                || self.chat_widget.pending_plugin_mentions_refresh != Some(request_id) =>
            {
                return;
            }
            AppEvent::FetchPermissionProfiles { request_id, .. }
            | AppEvent::PermissionProfilesLoaded { request_id, .. }
                if !self
                    .chat_widget
                    .permission_popup_request_is_current(request_id) =>
            {
                return;
            }
            // Accepted editor work keeps its order until this same editor returns.
            AppEvent::FetchMcpInventory { .. }
            | AppEvent::McpInventoryLoaded { .. }
            | AppEvent::CheckPlugins { .. }
            | AppEvent::PluginsChecked { .. }
            | AppEvent::FetchPluginsList { .. }
            | AppEvent::PluginsLoaded { .. }
            | AppEvent::PluginRemoteSectionsLoaded { .. }
            | AppEvent::OpenPermissionsPopup
            | AppEvent::OpenApprovalsPopup
            | AppEvent::SettingsSelectionClosed
            | AppEvent::SettingsSelectionSettled
            | AppEvent::FetchPermissionProfiles { .. }
            | AppEvent::PermissionProfilesLoaded { .. }
            | AppEvent::SelectPermissionProfile(_)
            | AppEvent::ApplyPermissionShortcut { .. }
            | AppEvent::ResolvePermissionProfile { .. }
            | AppEvent::OpenFullAccessConfirmation { .. }
            | AppEvent::OpenWindowsSandboxEnablePrompt { .. }
            | AppEvent::OpenWindowsSandboxFallbackPrompt { .. }
            | AppEvent::BeginWindowsSandboxElevatedSetup { .. }
            | AppEvent::BeginWindowsSandboxLegacySetup { .. }
            | AppEvent::EnableWindowsSandboxForAgentMode { .. }
            | AppEvent::UpdateAskForApprovalPolicy(_)
            | AppEvent::UpdateActivePermissionProfile(_)
            | AppEvent::UpdateApprovalsReviewer(_)
            | AppEvent::ScopedModelPicker { .. }
            | AppEvent::UpdateModel(_)
            | AppEvent::DisableUnavailableDaybreak { .. }
            | AppEvent::SwitchToDaybreakModel { .. }
            | AppEvent::UpdateReasoningEffort(_)
            | AppEvent::UpdatePlanModeReasoningEffort(_)
            | AppEvent::PersistPlanModeReasoningEffort(_)
            | AppEvent::ApplyModelSelection { .. }
            | AppEvent::PersistModelSelection { .. }
            | AppEvent::SelectSessionModel { .. }
            | AppEvent::AstraSelectedFromModelPicker { .. }
            | AppEvent::ApplyAdvancedReasoning { .. }
            | AppEvent::UpdateLunaReserveReasoning { .. }
            | AppEvent::PersistServiceTierSelection { .. }
            | AppEvent::ExportTranscript { .. }
            | AppEvent::OpenTranscriptExportFilePrompt { .. }
            | AppEvent::OpenReviewBranchPicker(_)
            | AppEvent::OpenReviewCommitPicker(_)
            | AppEvent::OpenReviewCustomPrompt
            | AppEvent::CodexOp(
                AppCommand::RunUserShellCommand { .. }
                | AppCommand::UserTurn { .. }
                | AppCommand::OverrideTurnContext { .. }
                | AppCommand::ReloadUserConfig
                | AppCommand::CleanBackgroundTerminals
                | AppCommand::Compact
                | AppCommand::SetThreadName { .. }
                | AppCommand::Review { .. },
            ) => {
                if matches!(
                    event,
                    AppEvent::OpenPermissionsPopup | AppEvent::OpenApprovalsPopup
                ) {
                    self.chat_widget.permission_popup_pending = true;
                    self.chat_widget
                        .set_queue_autosend_suppressed(/*suppressed*/ true);
                }
                self.focus_updates.push_back(event);
                return;
            }
            // Refreshes coalesce; navigation and terminal-wide actions expire with focus.
            AppEvent::RefreshThreadUsage { .. }
            | AppEvent::RefreshStatusLineWorkspaceHeadline { .. }
            | AppEvent::RestoreBackgroundTerminals(_)
            | AppEvent::RefreshWindowsSandbox { .. }
            | AppEvent::ApplyBackendBannerFallback { .. }
            | AppEvent::CodexOp(AppCommand::ListSkills { .. })
            | AppEvent::SkillsListLoaded { .. }
            | AppEvent::FetchModels { .. }
            | AppEvent::ModelsLoaded { .. }
            | AppEvent::ApiKeyCompatModelsLoaded { .. }
            | AppEvent::CloudAccountSkillsLoaded { .. }
            | AppEvent::RefreshCloudSkillPicker
            | AppEvent::RefreshCloudPluginPicker
            | AppEvent::RefreshPluginMentions
            | AppEvent::PluginMentionsLoaded { .. }
            | AppEvent::FetchInstalledConnectorMentions { .. }
            | AppEvent::InstalledConnectorMentionsLoaded { .. }
            | AppEvent::FetchConnectorsList { .. }
            | AppEvent::ConnectorsLoaded { .. }
            | AppEvent::CommitPendingUsageOutput
            | AppEvent::CommitPendingUsageOutputAfterStreamShutdown => {
                self.focus_updates
                    .retain(|pending| match (pending, &event) {
                        (AppEvent::CodexOp(a), AppEvent::CodexOp(b)) => {
                            std::mem::discriminant(a) != std::mem::discriminant(b)
                        }
                        _ => std::mem::discriminant(pending) != std::mem::discriminant(&event),
                    });
                self.focus_updates.push_back(event);
                return;
            }
            _ => return,
        }
        self.chat_widget.request_redraw();
    }
}
