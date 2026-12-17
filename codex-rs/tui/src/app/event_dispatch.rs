//! AppEvent dispatch for the TUI app.
//!
//! This module contains the exhaustive `AppEvent` dispatcher and exit-mode handling. Large domain
//! actions are delegated to focused app submodules so the central match remains the routing layer.

use super::model_defaults::ModelSelectionScope;
use super::rate_limit_refresh::RateLimitReadStatus;
use super::rate_limit_refresh::RateLimitRefreshOutcome;
use super::session_lifecycle::FreshSessionStart;
use super::session_lifecycle::ThreadAttachPresentation;
use super::*;
use crate::app_event::OverviewRemoval;
use crate::app_event::RateLimitReadError;
use crate::app_event::RecapTrigger;
use crate::app_event::ThreadTitleDestination;
use crate::app_server_session::ForkGoalContinuation;
use crate::app_server_session::ThreadSettingsOwner;
use crate::app_server_session::UnsupportedLegacyPermissionProfile;
use crate::app_server_session::turn_permissions_overrides;
use crate::backend_id::ThreadKey;
use crate::config_update::format_config_error;
use crate::external_agent_config_migration::flow::ExternalAgentConfigMigrationFlowOutcome;
use crate::pager_overlay::TranscriptHistoryState;
use crate::session_resume::cwds_differ;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ThreadGoalStatus;
use codex_app_server_protocol::ThreadStatus;
#[cfg(target_os = "windows")]
use codex_app_server_protocol::WindowsSandboxSetupMode;

pub(super) const SHUTDOWN_FIRST_EXIT_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 2);

impl App {
    pub(super) fn finish_thread_input_drain(
        &mut self,
        tui: &mut tui::Tui,
        transition: ThreadTransition,
    ) {
        if tui
            .discard_pending_input_after_thread_transition()
            .is_pending()
        {
            self.pending_input_drain = Some(transition);
            return;
        }
        self.pending_input_drain = None;
        if let ThreadTransition::PromptReverted(thread_id) = transition
            && self.chat_widget.thread_id() == Some(thread_id)
        {
            self.chat_widget
                .set_queue_autosend_suppressed(/*suppressed*/ false);
            self.chat_widget.emit_prompt_edit_thread_event();
        }
    }

    pub(crate) fn handle_event<'a>(
        &'a mut self,
        tui: &'a mut tui::Tui,
        app_server: &'a mut AppServerSession,
        event: AppEvent,
    ) -> futures::future::LocalBoxFuture<'a, Result<AppRunControl>> {
        let Some(event) = self.route_thread_view_event(tui, app_server, event) else {
            return Box::pin(async { Ok(AppRunControl::Continue) });
        };
        // Opening a Dot constructs a chat widget. Poll it without the larger dispatcher frame.
        if let AppEvent::Dot(event) = event {
            return Box::pin(async move {
                if !self.reconnect.offline || matches!(event, crate::dot::Event::PresentHistory(..))
                {
                    self.handle_dot(tui, app_server, event).await?;
                }
                Ok(AppRunControl::Continue)
            });
        }
        Box::pin(self.dispatch_event(tui, app_server, event))
    }

    #[rustfmt::skip]
    async fn dispatch_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        event: AppEvent,
    ) -> Result<AppRunControl> {
        let from_agents_overview = matches!(event, AppEvent::ForkAgentsOverviewThreadReady { .. });
        let event = if let AppEvent::ForkAgentsOverviewThreadReady { thread_id } = event {
            if self.current_displayed_thread_id() != Some(thread_id)
                || (self.thread_unavailable(thread_id)
                    && !self.chat_widget.is_external_writer_view())
            {
                self.chat_widget.fork_in_progress = false;
                return Ok(AppRunControl::Continue);
            }
            AppEvent::ForkCurrentSession { name: None }
        } else {
            event
        };
        // Release queued input guards even when the transition is rejected below.
        if matches!(event, AppEvent::RevertSessionForPromptEdit { .. }) {
            self.backtrack.revert_queued = false;
        }
        if matches!(event, AppEvent::ForkCurrentSession { .. }) {
            self.chat_widget.fork_in_progress = false;
        }
        if self.reconnect.offline && matches!(event, AppEvent::Exit(ExitMode::ShutdownFirst)) {
            return Ok(AppRunControl::Exit(ExitReason::UserRequested));
        }
        if self.reconnect.offline && matches!(event, AppEvent::OpenFeedback) {
            let thread = self.current_displayed_thread_id().map_or_else(
                || "Thread ID unavailable.".to_string(),
                |id| format!("Thread ID {id}"),
            );
            self.transcript_view.jump_to_latest();
            self.chat_widget.add_info_message(
                thread,
                Some("Reconnect and retry /feedback.".into()),
            );
            return Ok(AppRunControl::Continue);
        }
        if self.reconnect.offline
            && self.selected_backend_id() == app_server.backend_id()
            && matches!(&event, AppEvent::DynamicToolThreadStarted { .. } | AppEvent::TaskToolsAvailable { .. })
        {
            return Ok(AppRunControl::Continue);
        }
        if self.reconnect.offline
            && !matches!(
                &event,
                AppEvent::RetryReconnect
                    | AppEvent::CloudAccountAccessLost { .. }
                    | AppEvent::CloudAccountLoginChecked { .. }
                    | AppEvent::CloudAccountSkillsLoaded { .. }
                    | AppEvent::ExitFromReconnect
                    | AppEvent::OpenDaemonMenu
                    | AppEvent::OpenWarnings
                    | AppEvent::StatusLineSetup { .. }
                    | AppEvent::OpenStatuslinePicker(_)
                    | AppEvent::CloseStatuslinePicker(_)
                    | AppEvent::ChooseStatuslineProvider { .. }
                    | AppEvent::CreateCustomStatusline { .. }
                    | AppEvent::StatuslinePicker { .. }
                    | AppEvent::StatusLineSetupCancelled
                    | AppEvent::TerminalTitleSetup { .. }
                    | AppEvent::TerminalTitleSetupPreview { .. }
                    | AppEvent::TerminalTitleSetupCancelled
                    | AppEvent::OpenConfigEditor(_)
                    | AppEvent::Provider(_)
                    | AppEvent::SyntaxThemeSelected { .. }
                    | AppEvent::SyntaxThemePreviewed
                    | AppEvent::OpenKeymapActionMenu { .. }
                    | AppEvent::OpenKeymapReplaceBindingMenu { .. }
                    | AppEvent::OpenKeymapCapture { .. }
                    | AppEvent::OpenKeymapDebug
                    | AppEvent::KeymapCaptured { .. }
                    | AppEvent::KeymapCleared { .. }
                    | AppEvent::TestConfigNotification
                    | AppEvent::SendConfigTestNotification { .. }
                    | AppEvent::SaveConfigPreference(_)
                    | AppEvent::SaveReasoningSummary { .. }
                    | AppEvent::RefreshConfigReasoningSummary
                    | AppEvent::CopyWarning(_)
                    | AppEvent::UpdateWarnings { .. }
                    | AppEvent::CopySelection { .. }
                    | AppEvent::SelectTranscriptCopy { .. }
                    | AppEvent::ResumeQueuedInput(_)
                    | AppEvent::TranscriptCopyClosed
                    | AppEvent::ConfirmDaemonUpdate(_)
                    | AppEvent::RunDaemonUpdate(_)
                    | AppEvent::ThreadInterruptFailed(_)
                    | AppEvent::OlderThreadHistoryLoaded { .. }
                    | AppEvent::InsertHistoryCell(_)
                    | AppEvent::CloudFeedbackReady(..)
                    | AppEvent::InsertRecoveredHistoryCell { .. }
                    | AppEvent::CompleteBackgroundCommand(_)
                    | AppEvent::CommitRealtimeTranscriptHistory
                    | AppEvent::SideCreated { .. }
                    | AppEvent::SideChatRemovalFinished { .. }
                    | AppEvent::SideChatArchived { .. }
                    | AppEvent::SavedChatPrepared { .. } | AppEvent::SavedChatReleased { .. }
                    | AppEvent::StartQueuedSavedChat
                    | AppEvent::OpenSidebarAgent { .. }
                    | AppEvent::OpenSidebarDocument { .. }
                    | AppEvent::OpenModelSidebarDocument { .. }
                    | AppEvent::SidebarDocumentResolved { .. }
                    | AppEvent::SidebarDocumentLoaded { .. }
                    | AppEvent::SidebarFilesLoaded { .. }
                    | AppEvent::SavedSideChatsLoaded { .. }
                    | AppEvent::ThreadReplayFinished(_)
                    | AppEvent::ResetTranscriptForThreadSwitch
                    | AppEvent::ResetTranscriptForThreadSwitchPreservingScreen
                    | AppEvent::FinishPromptRevert { .. }
                    | AppEvent::ManagedWorktreeCreated(_)
                    | AppEvent::AgentsOverviewWorktreeCreated(_)
                    | AppEvent::ToggleAgentsOverviewPin { .. }
                    | AppEvent::AgentsOverviewPinToggled { .. }
                    | AppEvent::ThreadNameSaved { .. }
                    | AppEvent::ArchivePrimaryChecked(..)
                    | AppEvent::ArchiveFinished { .. }
                    | AppEvent::ResetRemovedVoice(..)
                    | AppEvent::OpenAgentsOverview
                    | AppEvent::OpenAgentsOverviewFromKey(_)
                    | AppEvent::ShowMoreAgentsOverview
                    | AppEvent::AgentsOverviewGroupsUpdated
                    | AppEvent::AgentsOverviewThreadsLoaded { .. }
                    | AppEvent::AgentsOverviewUsageLoaded { .. }
                    | AppEvent::AppendMessageHistoryEntry { .. }
                    | AppEvent::BeginInitialHistoryReplayBuffer
                    | AppEvent::BeginThreadSwitchHistoryReplayBuffer
                    | AppEvent::EndInitialHistoryReplayBuffer
                    | AppEvent::UserVerificationFinished { .. }
                    | AppEvent::DynamicToolCallCompleted { .. }
                    | AppEvent::DynamicToolThreadStarted { .. }
                    | AppEvent::TaskToolsAvailable { .. }
                    | AppEvent::ThreadTitleStarted { .. }
                    | AppEvent::GeneratedThreadTitle { .. }
                    | AppEvent::RecapStarted { .. }
                    | AppEvent::RecapGenerated { .. }
                    | AppEvent::FatalExitRequest(_)
            )
        {
            return Ok(AppRunControl::Continue);
        }
        let overview_action_thread = match &event {
            AppEvent::ForkAgentsOverviewThread { thread_id }
            | AppEvent::RenameAgentsOverviewThread { thread_id, .. }
            | AppEvent::RunAgentsOverviewAction { thread_id, .. }
            | AppEvent::StopAgentsOverviewThread { thread_id } => Some(*thread_id),
            _ => None,
        };
        let overview_action_owner = match &event {
            AppEvent::NewAgentsOverviewSession { backend_id, .. }
            | AppEvent::NewAgentsOverviewWorktree { backend_id, .. } => *backend_id,
            _ => overview_action_thread.and_then(|id| self.backend_registry.owner(id)),
        };
        if overview_action_owner.is_some_and(|owner| owner != app_server.backend_id()) {
            self.add_agents_overview_error("Open this task before using that action.".into());
            return Ok(AppRunControl::Continue);
        }
        if matches!(
            &event,
            AppEvent::OpenWindowsSandboxEnablePrompt { .. }
                | AppEvent::OpenWindowsSandboxFallbackPrompt { .. }
                | AppEvent::BeginWindowsSandboxElevatedSetup { .. }
                | AppEvent::BeginWindowsSandboxLegacySetup { .. }
                | AppEvent::EnableWindowsSandboxForAgentMode { .. }
        ) && !self.windows_sandbox_setup_is_local()
        {
            if matches!(
                &event,
                AppEvent::OpenWindowsSandboxFallbackPrompt { .. }
                    | AppEvent::EnableWindowsSandboxForAgentMode { .. }
            ) {
                #[cfg(any(target_os = "windows", test))]
                {
                    self.windows_sandbox.pending_setup = None;
                }
                self.chat_widget.clear_windows_sandbox_setup_status();
            }
            self.chat_widget.add_info_message(
                "Windows sandbox setup requires local connections and executors.".to_string(),
                /*hint*/ None,
            );
            return Ok(AppRunControl::Continue);
        }
        if self.chat_widget.has_misalignment_policy_violation()
            && matches!(
                event,
                AppEvent::OpenAgentPicker
                    | AppEvent::SelectAgentThread(_)
                    | AppEvent::OpenSidebarAgent { .. }
                    | AppEvent::StartSide { .. }
                    | AppEvent::ForkCurrentSession { .. }
                    | AppEvent::StartManagedWorktree {
                        mode: crate::app_event::ManagedWorktreeMode::Fork,
                        ..
                    }
                    | AppEvent::RevertSessionForPromptEdit { .. }
                    | AppEvent::SetThreadGoalDraft { .. }
                    | AppEvent::SetThreadGoalStatus {
                        status: ThreadGoalStatus::Active,
                        ..
                    }
            )
        {
            return Ok(AppRunControl::Continue);
        }

        if matches!(event, AppEvent::OpenDaemonMenu | AppEvent::OpenWarnings) {
            self.verify_managed_daemon().await;
        }

        // Keep the picker check and model update in one event without recursively polling this
        // large dispatcher on the TUI thread's stack.
        let event = match event {
            AppEvent::ScopedModelPicker { backend, thread_id, event } => {
                if backend != app_server.backend_id()
                    || thread_id != self.chat_widget.thread_id()
                    || self.chat_widget.model_catalog().provider_may_have_changed()
                {
                    return Ok(AppRunControl::Continue);
                }
                *event
            }
            event => event,
        };

        let (event, sparkle_model) = match event {
            AppEvent::AstraSelectedFromModelPicker {
                thread_id,
                model,
                action,
            } => {
                let should_offer = self.chat_widget.current_model() != model
                    && self.chat_widget.sparkle_thread_for_picker_action(&model) == Some(thread_id);
                let next_event = action.into_app_event(model.clone());
                (next_event, should_offer.then_some(model))
            }
            event => (event, None),
        };
        match event {
            AppEvent::SystemSleep => {
                if let Some(thread_id) = self.voice_owner_thread_id()
                    && let Some(owner) = self.voice_widget_for_thread(thread_id)
                {
                    owner.on_system_sleep();
                }
                self.repaint_agents_overview();
            }
            AppEvent::ThreadViewEvent { .. } | AppEvent::BackendCompletion { .. } => {}
            AppEvent::ThreadInterruptFailed(failure) => {
                self.report_interrupt_failure(failure);
            }
            AppEvent::RetryReconnect => {
                if self.can_retry_reconnect() {
                    self.retry_reconnect();
                }
            }
            AppEvent::ExitFromReconnect => {
                if self.can_retry_reconnect() {
                    self.confirm_reconnect_exit();
                }
            }
            AppEvent::OpenDaemonMenu => {
                let policy_error = if self.daemon_cli_executable.is_some()
                    && !matches!(self.app_server_target, AppServerTarget::Remote { .. } | AppServerTarget::Cloud)
                {
                    codex_app_server_daemon::ensure_updates_allowed().await.err().map(|error| error.to_string())
                } else {
                    None
                };
                self.open_daemon_menu(policy_error.as_deref());
            }
            AppEvent::RemoteControl(_) | AppEvent::RemoteControlForBackend { .. } | AppEvent::RemoteControlFinished { .. } => {}
            AppEvent::ConfirmDaemonRestart => self.confirm_daemon_restart(),
            AppEvent::RunDaemonRestart => {
                if self.chat_widget.remote_connection.as_ref().is_some_and(|connection| connection.is_managed_daemon)
                    && self.daemon_restart.is_none()
                {
                    self.daemon_restart = Some(tokio::spawn(codex_app_server_daemon::run(
                        codex_app_server_daemon::LifecycleCommand::Restart {
                            feature_overrides: Default::default(),
                        },
                    )));
                }
            }
            AppEvent::ConfirmDaemonUpdate(source) => {
                match codex_app_server_daemon::ensure_updates_allowed().await {
                    Ok(()) => self.confirm_daemon_update(source),
                    Err(error) => self.chat_widget.add_error_message(error.to_string()),
                }
            }
            AppEvent::RunDaemonUpdate(source) => {
                if let Err(error) = codex_app_server_daemon::ensure_updates_allowed().await {
                    self.chat_widget.add_error_message(error.to_string());
                    return Ok(AppRunControl::Continue);
                }
                self.pending_update_action = Some(UpdateAction::Daemon(source));
                return Ok(self.handle_exit_mode(app_server, ExitMode::Immediate).await);
            }
            AppEvent::UserVerificationApproved { prompt_cancelled, thread_id, server_name, request_id } => {
                if !prompt_cancelled.is_cancelled() {
                    Box::pin(self.start_user_verification(app_server, thread_id, server_name, request_id, prompt_cancelled)).await?;
                }
            }
            AppEvent::UserVerificationFinished { prompt_cancelled, backend_id: _, thread_id, server_name, request_id, attempt_id, result } => {
                // Keep this RPC future out of the event loop's stack frame.
                if !prompt_cancelled.is_cancelled() {
                    Box::pin(self.finish_user_verification(app_server, thread_id, server_name, request_id, attempt_id, result)).await?;
                }
            }
            AppEvent::ReviewMisalignment(review) => {
                self.open_misalignment_review(tui, review);
            }
            AppEvent::ContinueMisalignment(review) => {
                self.continue_misalignment(app_server, review).await;
            }
            AppEvent::CloseMisalignmentReview => self.chat_widget.show_misalignment_policy_precaution(),
            // A newer refresh can finish before the one background startup request.
            AppEvent::SkillsListLoaded { .. } if self.skill_load_warnings.startup_complete => {}
            AppEvent::SkillsListLoaded { ref cwd, .. }
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                    || self.chat_widget.session_cwd() != cwd =>
            {
                self.skill_load_warnings.startup_complete = true;
            }
            AppEvent::PluginMentionsLoaded { backend, request_id, ref cwd, .. }
                if backend != app_server.backend_id()
                    || self.chat_widget.pending_plugin_mentions_refresh != Some(request_id)
                    || cwds_differ(cwd, self.config.cwd.as_path()) => {}
            AppEvent::ChooseNewSessionCheckout { name }
                if self.chat_widget.managed_worktree_available() =>
            {
                self.chat_widget
                    .open_session_checkout_picker(crate::app_event::ManagedWorktreeMode::New, name);
            }
            AppEvent::ChooseNewSessionCheckout { name }
            | AppEvent::NewSession { name }
            | AppEvent::NewSessionInCurrentWorktree { name } => {
                crate::boxed_future!(self.start_fresh_session(
                    tui, app_server, FreshSessionStart::NewConversation,
                    /*initial_user_message*/ None, name,
                ))
                .await;
                if self.chat_widget.has_misalignment_policy_violation() {
                    self.chat_widget.show_misalignment_policy_precaution();
                }
            }
            AppEvent::ContinueProviderChat { thread_id } => {
                // A queued shortcut must still refer to the locked chat on screen.
                if self.chat_widget.thread_id() == Some(thread_id)
                    && self.chat_widget.has_provider_error()
                    && let Some(path) = self.chat_widget.rollout_path()
                {
                    let name = self
                        .chat_widget
                        .thread_name()
                        .filter(|name| !name.trim().is_empty())
                        .map_or_else(
                            || "our previous conversation".to_string(),
                            |name| format!("“{name}”"),
                        );
                    let message = format!(
                        "Read {name} and let’s continue where we left off.\n\nSaved conversation: {}",
                        path.display(),
                    );
                    crate::boxed_future!(self.start_fresh_session(
                        tui,
                        app_server,
                        FreshSessionStart::PreserveCurrentView(None),
                        /*initial_user_message*/ None,
                        /*new_thread_name*/ None,
                    ))
                    .await;
                    if self
                        .chat_widget
                        .thread_id()
                        .is_some_and(|new_id| new_id != thread_id)
                    {
                        self.chat_widget
                            .restore_user_message_to_composer(message.into());
                    }
                }
            }
            AppEvent::StartManagedWorktree { mode, name } => {
                if self.pending_start_managed_worktree.is_some() {
                    self.chat_widget
                        .add_error_message("A worktree is already being created.".to_string());
                } else {
                    self.pending_start_managed_worktree = Some((mode, name));
                }
            }
            AppEvent::ManagedWorktreeCreated(created) => {
                self.pending_managed_worktree_created = Some(created);
            }
            AppEvent::BrowseManagedWorktrees => {
                if let Some(request) = self.chat_widget.request_managed_worktrees() {
                    crate::worktree_browser::fetch(
                        request,
                        self.config.codex_home.to_path_buf(),
                        app_server.request_handle(),
                        self.app_event_tx.clone(),
                    );
                }
            }
            AppEvent::ManagedWorktreesLoaded { request, result } => {
                self.chat_widget.on_managed_worktrees_loaded(request, result);
            }
            AppEvent::ManagedWorktreeAction { request, action } => {
                if let Some(event) = self.chat_widget.managed_worktree_action(&request, action) {
                    self.app_event_tx.send(event);
                }
            }
            AppEvent::ShowManagedWorktreeActions { request, entry } => {
                self.chat_widget.show_managed_worktree_actions(request, entry);
            }
            AppEvent::ConfirmManagedWorktreeRemoval { request, root } => {
                self.chat_widget.confirm_managed_worktree_removal(request, root);
            }
            AppEvent::RemoveManagedWorktree { request, root } => {
                if self.chat_widget.worktree_request_is_current(&request)
                    && !request.cwd.starts_with(&root)
                {
                    let codex_home = self.config.codex_home.to_path_buf();
                    let tx = self.app_event_tx.clone();
                    tokio::spawn(async move {
                        let result = crate::worktree_browser::remove(
                            codex_home,
                            request.cwd,
                            root.clone(),
                        )
                        .await
                        .map_err(|error| error.to_string());
                        tx.send(AppEvent::ManagedWorktreeRemoved { root, result });
                    });
                }
            }
            AppEvent::ManagedWorktreeRemoved { root, result } => match result {
                Ok(()) => self.chat_widget.add_info_message(
                    format!("Removed worktree at {}. Thread history was kept.", root.display()),
                    /*hint*/ None,
                ),
                Err(error) => self.chat_widget.add_error_message(format!(
                    "Could not remove worktree at {}: {error}",
                    root.display()
                )),
            },
            AppEvent::ChangeWorkingDirectory {
                thread_id,
                requested_cwd,
            } => {
                if self.pending_working_directory_change.is_some()
                    || self.root_thread_id() != Some(thread_id)
                    || !self.chat_widget.can_change_working_directory(thread_id)
                {
                    self.chat_widget.add_error_message(
                        "Changing directories requires an idle primary session without queued input."
                            .to_string(),
                    );
                } else if crate::uses_remote_workspace_or_environment(
                    &self.app_server_target,
                    self.environment_manager.as_ref(),
                ) {
                    self.chat_widget.add_error_message(
                        "Changing directories is not supported for remote workspaces or remote execution environments."
                            .to_string(),
                    );
                } else {
                    let cwd = AbsolutePathBuf::resolve_path_against_base(
                        requested_cwd.as_path(),
                        self.chat_widget.config_ref().cwd.as_path(),
                    );
                    match std::fs::metadata(cwd.as_path()) {
                        Ok(metadata) if metadata.is_dir() => {
                            self.pending_working_directory_change =
                                Some(working_directory::PendingWorkingDirectoryChange {
                                    source_thread_id: thread_id,
                                    source_cwd: self.config.cwd.clone(),
                                    destination: cwd,
                                });
                        }
                        Ok(_) => self
                            .chat_widget
                            .add_error_message(format!("Not a directory: {}", cwd.display())),
                        Err(error) => self.chat_widget.add_error_message(format!(
                            "Cannot access directory {}: {error}",
                            cwd.display()
                        )),
                    }
                }
            }
            AppEvent::StartupThreadStarted { result, cloud_environment, .. } => {
                let thread_id = result.as_ref().ok().map(|started| started.session.thread_id);
                self.handle_startup_thread_started(app_server, result).await?;
                if let Some(thread_id) = thread_id
                    && self.thread_views.current_key() == Some(app_server.backend_id().thread(thread_id))
                    && let Some(environment) = cloud_environment
                {
                    self.threads.overview.draft_cloud_environments.insert(thread_id, (app_server.backend_id(), environment));
                }
            }
            AppEvent::DynamicToolThreadStarted {
                backend_id, thread,
                task_tools_available,
                registered,
            } => {
                let Ok(thread_id) = ThreadId::from_string(&thread.id) else {
                    return Ok(AppRunControl::Continue);
                };
                if backend_id.is_some_and(|owner| {
                    owner != app_server.backend_id() || self.backend_registry.request_handle(owner).is_none()
                }) || !self.backend_registry.observe(app_server.backend_id(), thread_id) {
                    return Ok(AppRunControl::Continue);
                }
                self.threads.overview
                    .dispatched_requests
                    .entry(thread_id)
                    .or_default();
                if task_tools_available {
                    app_server.remember_task_tool_thread(thread_id);
                }
                // Fallback metadata must not replay after fresh reads or newer notifications.
                if !thread.ephemeral
                    && !self.threads.overview.removed_threads.contains(&thread_id)
                    && !self.threads.overview.threads.get(&thread_id).is_some_and(Option::is_some) {
                    self.threads.overview.search_matches.remove(&thread_id);
                    self.threads.overview.threads.insert(thread_id, Some(thread));
                    self.threads.overview.refresh_thread_ids.insert(thread_id);
                }
                self.refresh_changed_agents_overview_threads(app_server);
                self.repaint_agents_overview();
                let _ = registered.send(());
            }
            AppEvent::DynamicToolCallCompleted { backend_id, generation, request_id, response } => {
                let key = (backend_id, request_id);
                if self.threads.dynamic_tool_tasks.get(&key).is_some_and(|task| task.generation == generation)
                    && let Some(task) = self.threads.dynamic_tool_tasks.remove(&key)
                {
                    self.queue_tool_reply(task, response);
                }
            }
            AppEvent::OpenStatuslinePicker(key) => {
                if self.chat_widget.active_view_is(crate::bottom_pane::StatusLineSetupView::VIEW_ID) {
                    self.open_statusline_picker(app_server);
                    self.chat_widget.suppress_current_view_key_until_release(
                        key,
                        Instant::now(),
                        crate::activation_key_guard::ActivationKeySuppression::ViewTransition,
                    );
                }
            }
            AppEvent::CloseStatuslinePicker(scan) => {
                if self.statusline_picker.as_ref().is_some_and(|picker| picker.id == scan) {
                    self.statusline_picker = None;
                }
            }
            AppEvent::ChooseStatuslineProvider { scan, id, key } => self.choose_statusline_provider(scan, id, key, app_server).await,
            AppEvent::CreateCustomStatusline { backend, thread_id, key } => {
                if app_server.thread_params_mode() != crate::ThreadParamsMode::Cloud
                    && self.chat_widget.custom_statusline_enabled()
                    && self.chat_widget.active_view_is(crate::bottom_pane::StatusLineSetupView::VIEW_ID)
                    && self.chat_widget.model_catalog().backend == backend
                    && backend.is_none_or(|id| id == app_server.backend_id())
                    && self.current_displayed_thread_id() == thread_id
                {
                    crate::boxed_future!(self.start_statusline_authoring(tui, app_server)).await;
                    if self.current_displayed_thread_id() != thread_id {
                        self.chat_widget.suppress_current_view_key_until_release(
                            key,
                            Instant::now(),
                            crate::activation_key_guard::ActivationKeySuppression::PressOnlyFallback,
                        );
                    }
                }
            }
            AppEvent::StatuslinePicker { scan, updates } => self.finish_statusline_discovery(scan, updates, app_server),
            AppEvent::StatuslineRead(event) => {
                self.thread_views.current_mut().chat_widget.handle_statusline_read(event, app_server, &self.statusline_metrics, &self.config).await;
            }
            AppEvent::TaskToolsAvailable { backend_id, thread_id } => {
                if backend_id == app_server.backend_id() {
                    app_server.remember_task_tool_thread(thread_id);
                }
            }
            AppEvent::RequestOlderScrollbackHistory { thread_id } => {
                if self.chat_widget.thread_id() == Some(thread_id)
                    && self.overlay.is_none()
                    && self.scrollback_has_older_history
                    && !app_server.pages_on_demand(Some(thread_id))
                {
                    self.request_older_history_page(app_server, thread_id);
                }
            }
            AppEvent::OlderThreadHistoryLoaded { key, cursor, result } => {
                if key.backend_id != app_server.backend_id() {
                    return Ok(AppRunControl::Continue);
                }
                let thread_id = key.thread_id;
                if let Err(err) = self
                    .handle_older_history_page(tui, app_server, thread_id, &cursor, result)
                    .await
                {
                    app_server.cancel_older_history_page(thread_id, &cursor);
                    self.fail_older_history_page(tui, thread_id);
                    tracing::warn!(%thread_id, error = %err, "failed to load older transcript history");
                }
            }
            AppEvent::OpenWarnings => self.open_warnings(),
            AppEvent::UpdateWarnings { transcript, dismissed, kept } => {
                if !Arc::ptr_eq(&transcript, &self.chat_widget.warning_display_state.transcript) {
                    return Ok(AppRunControl::Continue);
                }
                let state = &mut self.chat_widget.warning_display_state.dismissed;
                state.extend(dismissed.into_iter().map(|entry| (entry.id, entry.details)));
                for entry in kept {
                    if state.get(&entry.id) == Some(&entry.details) {
                        state.remove(&entry.id);
                    }
                }
                self.chat_widget.warning_display_state.synced_cells = None;
                tui.frame_requester().schedule_frame();
            }
            AppEvent::CopyWarning(text) => {
                let result = tui.copy_transcript_selection(&text, crate::clipboard_copy::CopyFormat::PlainText);
                self.chat_widget.show_selection_copy_result(result);
            }
            AppEvent::OpenTranscriptExportFilePrompt { alternative_to } => {
                match alternative_to {
                    Some(path) => self.chat_widget.show_transcript_checkpoint_prompt(&path),
                    None => self.chat_widget.show_transcript_export_file_prompt(),
                }
            }
            AppEvent::ExportTranscript { destination } => {
                if let Err(error) = self.export_transcript(tui, app_server, destination).await {
                    self.chat_widget
                        .add_error_message(format!("Export failed: {error}"));
                }
                if self.chat_widget.no_modal_or_popup_active() {
                    self.chat_widget
                        .set_queue_autosend_suppressed(/*suppressed*/ false);
                    self.chat_widget.maybe_send_next_queued_input();
                }
            }
            AppEvent::ResumeQueuedInput(hold) => {
                drop(hold);
                self.chat_widget.maybe_send_next_queued_input();
            }
            AppEvent::TranscriptCopyClosed => {
                self.chat_widget.maybe_send_next_queued_input();
            }
            AppEvent::SelectTranscriptCopy { guard } => {
                self.refresh_owned_transcript(tui)?;
                let view = self.thread_views.current_mut();
                if !view.transcript_view.begin_copy_mode(&view.transcript_cells, Some(guard)) {
                    self.chat_widget.add_info_message("Nothing to copy".into(), /*hint*/ None);
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::CopySelection { text, label, format, feedback } => {
                let result = tui.clipboard.copy(text, format, tui.frame_requester());
                self.chat_widget.report_copy_result(&label, &result, feedback);
            }
            AppEvent::ClearUi { name } => {
                if self.reject_pending_permission_root_switch() {
                    return Ok(AppRunControl::Continue);
                }
                self.clear_terminal_ui(tui, /*redraw_header*/ false)?;
                self.reset_app_ui_state_after_clear();

                crate::boxed_future!(self.start_fresh_session(
                    tui,
                    app_server,
                    FreshSessionStart::PreserveCurrentView(Some(ThreadStartSource::Clear)),
                    /*initial_user_message*/ None,
                    name,
                ))
                .await;
            }
            AppEvent::RawOutputModeChanged { enabled } => {
                self.apply_raw_output_mode(tui, enabled, /*notify*/ false);
            }
            AppEvent::ImplementPlanInFreshSession { plan } => {
                crate::boxed_future!(self.implement_plan_in_fresh_session(tui, app_server, plan)).await?;
            }
            AppEvent::OpenResumePicker => {
                self.pending_open_resume_picker = true;
            }
            AppEvent::OpenExternalAgentConfigMigration => {
                let cwd = if self.chat_widget.thread_id().is_some()
                    || !app_server.uses_remote_workspace()
                {
                    Some(self.chat_widget.config_ref().cwd.to_path_buf())
                } else {
                    app_server.remote_cwd_override().map(Path::to_path_buf)
                };
                match crate::external_agent_config_migration::flow::handle_external_agent_config_migration_prompt(
                    tui,
                    app_server,
                    cwd.as_deref(),
                )
                .await
                {
                    Ok(ExternalAgentConfigMigrationFlowOutcome::Started(lines)) => {
                        self.chat_widget.add_plain_history_lines(lines);
                    }
                    Ok(ExternalAgentConfigMigrationFlowOutcome::NoItems) => {
                        self.chat_widget.add_info_message(
                            crate::external_agent_config_migration::flow::EXTERNAL_AGENT_CONFIG_MIGRATION_NO_ITEMS_MESSAGE
                                .to_string(),
                            /*hint*/ None,
                        );
                    }
                    Ok(ExternalAgentConfigMigrationFlowOutcome::Cancelled) => {}
                    Ok(ExternalAgentConfigMigrationFlowOutcome::TerminalError(err)) => {
                        return Err(err.into());
                    }
                    Err(error_message) => {
                        self.chat_widget.add_error_message(error_message);
                    }
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::ResumeUnarchivedThread(thread_id) => {
                if self.current_displayed_thread_id() == Some(thread_id)
                    && self.chat_widget.is_archived_view()
                    && self.threads.thread_event_channels.get(&thread_id).is_some_and(|channel| !channel.archived)
                {
                    archived_thread::resume_after_unarchive(self, tui, app_server, thread_id).await;
                }
            }
            AppEvent::ResumeSessionByIdOrName(id_or_name) => {
                match crate::lookup_session_target_with_app_server(
                    crate::resume_picker::SessionPickerAction::Resume,
                    app_server,
                    &self.config,
                    &id_or_name,
                )
                .await
                {
                    Ok(Some(target_session)) => {
                        return self
                            .resume_target_session(tui, app_server, target_session)
                            .await;
                    }
                    Ok(None) => {
                        self.chat_widget.add_error_message(format!(
                            "No saved chat found matching '{id_or_name}'."
                        ));
                    }
                    Err(err)
                        if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                            && matches!(
                                err.downcast_ref::<TypedRequestError>(),
                                Some(TypedRequestError::Server { method, source })
                                    if method == "thread/read"
                                        && source.message == "Open this cloud conversation before reading its transcript."
                            ) =>
                    {
                        self.chat_widget.add_error_message(
                            "Run /resume without an ID and select the Cloud chat from the picker."
                                .to_string(),
                        );
                    }
                    Err(err) => {
                        if !self.recover_transport_error(&err) {
                            self.chat_widget.add_error_message(err.to_string());
                        }
                    }
                }
            }
            AppEvent::RetryCloudTask(key) => self.retry_cloud_task(key),
            AppEvent::FocusCloudTask(_)
            | AppEvent::ResumeBackendSession(_)
            | AppEvent::CycleNewConversationBackend
            | AppEvent::ChooseCloudEnvironment
            | AppEvent::StartCloudConversation { .. } => {
                unreachable!("backend selection is handled by the session manager")
            }
            AppEvent::ArchiveCurrentThread => {
                return self.archive_current_thread(tui, app_server).await;
            }
            AppEvent::RequestSideArchive(target) => {
                sidebar_close::confirm_archive(self, target).await;
            }
            AppEvent::ArchiveSideThread { thread_id, key } => {
                if self.current_displayed_thread_id() == Some(thread_id) {
                    if let Err(err) = crate::boxed_future!(sidebar_close::execute(self, tui, app_server, thread_id, sidebar_close::Action::Archive)).await
                        && !self.recover_transport_error(&err)
                    {
                        self.chat_widget.add_error_message(err.to_string());
                    }
                    self.chat_widget.suppress_current_view_key_until_release(
                        key,
                        Instant::now(),
                        crate::activation_key_guard::ActivationKeySuppression::PressOnlyFallback,
                    );
                }
            }
            AppEvent::ArchivePrimaryChecked(key, removes_primary) => {
                if let Some(archive) = self.threads.overview.pending_archives.get_mut(&key) {
                    archive.targets.extend(archive.unchecked_primary.take().filter(|_| removes_primary));
                    if !removes_primary {
                        let input = archive.input_hold.take_if(|(k, _)| !archive.targets.contains(&k.thread_id) && !archive.restored.contains(&k.thread_id));
                        self.resume_archive_work(key, input);
                    }
                    self.repaint_agents_overview();
                }
            }
            AppEvent::ArchiveFinished { backend_id, thread_id, result, mut overview } => {
                let key = backend_id.thread(thread_id);
                if let Some(mut archive) = self.threads.overview.pending_archives.remove(&key) {
                    if result.is_ok() {
                        if let Some(removal) = &overview && removal.removes_subtree {
                            archive.targets.extend(self.known_thread_subtree(thread_id));
                            archive.targets.extend(removal.detached);
                        }
                        self.threads.overview.refresh_thread_ids.extend(archive.targets.intersection(&archive.restored));
                        archive.targets.retain(|id| !archive.restored.contains(id));
                        if let Some(removal) = &mut overview {
                            removal.detached = self.root_thread_id().filter(|id| archive.targets.contains(id));
                            if backend_id == app_server.backend_id() && removal.detached.is_some() && !removal.removes_subtree {
                                self.capture_session_inputs().await;
                                self.retain_thread_subscriptions();
                                self.threads.thread_event_channels.remove(&thread_id);
                            }
                            self.prepare_agents_overview_removal(&archive.targets);
                        }
                        self.threads.dynamic_tool_tasks.retain(|(backend, _), task| {
                            *backend != backend_id || !ThreadId::from_string(&task.source).is_ok_and(|id| archive.targets.contains(&id))
                        });
                        for thread_id in archive.targets {
                            self.cancel_archived_cloud_send(backend_id.thread(thread_id));
                            self.threads.input_states.remove(&backend_id.thread(thread_id));
                            self.threads.overview.dispatched_requests.remove(&thread_id);
                            self.track_agents_overview_notification(&ServerNotification::ThreadArchived(
                                codex_app_server_protocol::ThreadArchivedNotification {
                                    thread_id: thread_id.to_string(),
                                },
                            ));
                            if overview.is_some() {
                                self.forget_parked_root(backend_id.thread(thread_id));
                                self.threads.overview.refresh_notifications.remove(&thread_id);
                            } else {
                                self.discard_thread_local_state(thread_id).await;
                            }
                        }
                    }
                    let input = archive.input_hold.take_if(|(k, _)| result.is_err()
                        && !archive.restored.contains(&k.thread_id)
                        && overview.as_ref().and_then(|r| r.detached) != Some(k.thread_id));
                    self.resume_archive_work(key, input);
                    if let Some(mut removal) = overview {
                        removal.detached = removal.detached.filter(|id| !archive.restored.contains(id));
                        if result.is_err() && removal.removes_subtree && let Some(id) = removal.detached {
                            self.forget_parked_root(backend_id.thread(id));
                        }
                        let result = result.map_err(|error| format!("{thread_id}: {error}"));
                        self.finish_overview_removal(tui, app_server, backend_id, removal, result).await?;
                        return Ok(AppRunControl::Continue);
                    }
                    if let Err(error) = result {
                        self.threads.overview.refresh_thread_ids.insert(thread_id);
                        self.add_agents_overview_error(format!("Failed to archive thread {thread_id}: {error}"));
                    }
                    self.repaint_agents_overview();
                    if !self.reconnect.offline && (backend_id == app_server.backend_id() || archive.restored.contains(&thread_id)) {
                        self.refresh_changed_agents_overview_threads(app_server);
                    }
                }
            }
            AppEvent::DeleteCurrentThread => {
                return self.delete_current_thread(tui, app_server).await;
            }
            AppEvent::ForkCurrentSession { name } => {
                let from_locked_thread = self.chat_widget.is_external_writer_view();
                let source = if from_agents_overview {
                    "agents_overview_shortcut"
                } else if from_locked_thread {
                    "locked_thread_shortcut"
                } else {
                    "slash_command"
                };
                self.session_telemetry.counter(
                    "codex.thread.fork",
                    /*inc*/ 1,
                    &[("source", source)],
                );
                self.chat_widget
                    .add_plain_history_lines(vec!["/fork".magenta().into()]);
                if let Some(thread_id) = self.chat_widget.thread_id() {
                    if self.threads.pending_server_profiles.contains_key(&thread_id) {
                        self.chat_widget.add_error_message(
                            "Wait for permissions to update before forking.".into(),
                        );
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget.fork_in_progress = true;
                    // This handler awaits the fork outside the draw loop. Paint before waiting.
                    let screen_size = tui.prepare_draw_size()?;
                    self.handle_draw_pre_render(tui, screen_size)?;
                    self.chat_widget.pre_draw_tick();
                    self.render_chat_widget_frame(tui, screen_size)?;
                    self.refresh_in_memory_config_from_disk_best_effort("forking the thread")
                        .await;
                    let mut fork_config = self.config.clone();
                    fork_config.daybreak_enabled = self.chat_widget.daybreak_enabled;
                    fork_config.model_provider_id.clone_from(&self.chat_widget.config_ref().model_provider_id);
                    fork_config.model = Some(self.chat_widget.current_model().to_string());
                    fork_config.service_tier = self.chat_widget.configured_service_tier();
                    fork_config.model_reasoning_effort =
                        self.chat_widget.current_reasoning_effort();
                    let selected_profile = self.selected_server_profile(thread_id);
                    let fork = app_server.fork_thread_at(
                        &self.local_settings,
                        fork_config,
                        self.chat_widget.fork_parent_permissions().as_ref().filter(|_| !from_locked_thread),
                        thread_id,
                        /*last_turn_id*/ None,
                        /*before_turn_id*/ None,
                        ForkGoalContinuation::StartIfIdle,
                        selected_profile.as_ref(),
                    ).await;
                    match self.accept_primary_session(app_server, fork).await {
                        Ok(mut forked) => {
                            let retained_input = from_locked_thread
                                .then(|| self.chat_widget.capture_thread_input_state())
                                .flatten();
                            let name_error = if let Some(name) = name {
                                match app_server
                                    .thread_set_name(forked.session.thread_id, name.clone())
                                    .await
                                {
                                    Ok(()) => {
                                        forked.session.thread_name = Some(name);
                                        None
                                    }
                                    Err(err) => {
                                        Some(format!("Failed to name the forked session: {err}"))
                                    }
                                }
                            } else {
                                None
                            };
                            self.retain_thread_subscriptions();
                            match self
                                .replace_chat_widget_with_app_server_thread(
                                    tui,
                                    forked,
                                    ThreadAttachPresentation::SessionLineage,
                                    /*initial_user_message*/ None,
                                )
                                .await
                            {
                                Ok(()) => {
                                    if selected_profile.is_some() {
                                        self.adopt_inherited_server_selection();
                                    }
                                    // Keep local input without replacing the fork's running state.
                                    self.chat_widget.restore_reconnected_input(retained_input, &[]);
                                    if from_agents_overview && self.agents_overview.workspace.is_open() {
                                        self.focus_workspace_composer(tui);
                                        self.repaint_agents_overview();
                                    }
                                    if let Some(err) = name_error {
                                        self.chat_widget.add_error_message(err);
                                    }
                                    self.chat_widget.add_info_message(
                                        "Fork created. You can continue here.".to_string(),
                                        /*hint*/ None,
                                    );
                                }
                                Err(err) => {
                                    self.chat_widget.add_error_message(format!(
                                        "Failed to attach to forked app-server thread: {err}"
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            self.chat_widget.add_error_message(format!(
                                "Failed to fork current session through the app server: {err}"
                            ));
                        }
                    }
                    if from_locked_thread || from_agents_overview {
                        // Repeated fork shortcuts must not act on the resulting view.
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    }
                } else {
                    self.chat_widget.add_error_message(
                        "A thread must contain at least one turn before it can be forked."
                            .to_string(),
                    );
                }

                self.chat_widget.fork_in_progress = false;
                if !from_agents_overview {
                    self.chat_widget.maybe_send_next_queued_input();
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::RevertSessionForPromptEdit {
                thread_id,
                selected_cell,
                mut prompt,
            } => {
                if self.chat_widget.thread_id() != Some(thread_id) {
                    return Ok(AppRunControl::Continue);
                }
                if self.app_server_target.uses_remote_workspace()
                    && (!prompt.local_images.is_empty()
                        || prompt.text.trim_start().starts_with(['/', '!']))
                {
                    self.chat_widget.add_error_message(
                        "This remote prompt contains local image paths or command syntax that cannot be restored safely. Write a new message and reattach any images.".into(),
                    );
                    tui.frame_requester().schedule_frame();
                    return Ok(AppRunControl::Continue);
                }
                if self.threads.pending_server_profiles.contains_key(&thread_id) {
                    self.chat_widget.restore_user_message_to_composer(prompt);
                    self.chat_widget.add_error_message(
                        "Wait for permissions to update before editing this prompt.".into(),
                    );
                    self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    return Ok(AppRunControl::Continue);
                }
                let Some(index) = self.transcript_cells.iter().position(|cell| Arc::ptr_eq(cell, &selected_cell)) else {
                    self.restore_backtrack_prompt_after_revert_error(prompt, "the selected prompt is no longer visible");
                    self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                    return Ok(AppRunControl::Continue);
                };
                let nth_user_message = crate::app_backtrack::user_count(&self.transcript_cells[..index]);
                let selection: Result<(String, Vec<Turn>)> = async {
                    let channel = self.threads.thread_event_channels.get(&thread_id)
                        .ok_or_else(|| color_eyre::eyre::eyre!("the selected thread is no longer available"))?;
                    let (loaded, latest_turn_id) = {
                        let store = channel.store.lock().await;
                        let loaded = crate::app_backtrack::loaded_prompt_boundaries(&store.turns);
                        (loaded, store.latest_turn_id.clone())
                    };
                    let anchor = loaded.iter().find(|(_, item)| item.is_some()).or_else(|| loaded.last());
                    let mut thread = app_server.thread_read(thread_id, /*include_turns*/ false).await?;
                    app_server.hydrate_initial_thread_history(
                        &mut thread,
                        /*turn_cursor*/ None,
                        /*item_cursor*/ None,
                        /*config*/ None,
                        /*local_settings*/ None,
                        anchor.map_or(
                            crate::app_server_session::HistoryHydrationScope::Complete,
                            |(turn_id, _)| crate::app_server_session::HistoryHydrationScope::ThroughTurn(turn_id),
                        ),
                    ).await?;
                    if thread.turns.last().map(|turn| &turn.id) != latest_turn_id.as_ref() {
                        color_eyre::eyre::bail!("thread history changed; reload the session before editing this prompt");
                    }
                    let before_turn_id = crate::app_backtrack::backtrack_revert_before_turn_id(
                        self.chat_widget.mention_projection(),
                        &mut thread.turns,
                        &loaded,
                        nth_user_message,
                        &mut prompt,
                    )?;
                    Ok((before_turn_id, thread.turns))
                }.await;
                let (before_turn_id, mut retained_turns) = match selection {
                    Ok(selection) => selection,
                    Err(err) => {
                        self.restore_backtrack_prompt_after_revert_error(prompt, err);
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                        return Ok(AppRunControl::Continue);
                    }
                };
                let reverted = match app_server.revert_thread(thread_id, before_turn_id).await {
                    Ok(reverted) => reverted,
                    Err(err) => {
                    // Validation and unsupported-method errors leave history unchanged. Other
                    // failures can arrive after the server has already committed the revert.
                    if matches!(&err, codex_app_server_client::TypedRequestError::Server { source, .. }
                        if matches!(source.code, -32602..=-32600)) {
                        self.restore_backtrack_prompt_after_revert_error(prompt, err);
                        self.finish_thread_input_drain(tui, ThreadTransition::DiscardTypeahead);
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget.restore_user_message_to_composer(prompt);
                    return Err(color_eyre::Report::new(err).wrap_err("prompt edit could not be confirmed; resume this session to reload its history"));
                    }
                };
                self.chat_widget.restore_user_message_to_composer(prompt.clone());
                // Stop on any post-mutation failure: accepting input against the old displayed
                // transcript would hide the fact that server history has already changed.
                tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
                    while let Some(event) = app_server.next_event().await {
                        let is_reverted = event.backend_id == app_server.backend_id() && matches!(
                            &event.event,
                            AppServerEvent::ServerNotification(notification)
                                if matches!(notification.as_ref(), ServerNotification::ThreadReverted(notification)
                                    if notification.thread_id == thread_id.to_string())
                        );
                        self.handle_backend_event(app_server, event).await;
                        if is_reverted {
                            return Ok(());
                        }
                    }
                    Err(color_eyre::eyre::eyre!("app-server disconnected"))
                }).await
                    .wrap_err("history was reverted, but refreshing the session timed out; resume this session to reload it")??;
                app_server.refresh_reverted_history(thread_id, &reverted, &mut retained_turns).await
                    .wrap_err("history was reverted, but refreshing retained items failed; resume this session to reload it")?;
                // Preserve the widget and unrelated threads; only replace this replay store.
                self.chat_widget.restore_thread_input_state(
                    /*input_state*/ None,
                    crate::chatwidget::ThreadInputStateRestoreMode { preserve_in_flight_turn: false },
                );
                self.chat_widget.restore_user_message_to_composer(prompt);
                self.chat_widget.set_queue_autosend_suppressed(/*suppressed*/ true);
                self.abort_thread_event_listener(thread_id);
                if let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id) {
                    for event in channel.pending_events.drain(..) {
                        if let ThreadBufferedEvent::Notification(notification) = event {
                            self.thread_views.current_mut().chat_widget.handle_server_notification(*notification, Some(ReplayKind::ThreadSnapshot));
                        }
                    }
                }
                let mut session = self.threads.thread_event_channels.get(&thread_id)
                    .ok_or_else(|| color_eyre::eyre::eyre!("reverted thread is no longer available"))?
                    .store.lock().await.session.clone()
                    .ok_or_else(|| color_eyre::eyre::eyre!("reverted thread has no session"))?;
                session.rollout_path = reverted.thread.path.clone();
                self.threads.thread_event_channels.remove(&thread_id);
                self.thread_views.detach();
                self.recap.reset_for_new_thread(Instant::now());
                self.recap.seed_from_turns(&retained_turns, Instant::now());
                self.threads.retain_realtime_replay_state(
                    &mut self.thread_views.current_mut().chat_widget,
                    /*preserve_display*/ false,
                );
                self.threads.forget_realtime_replay_thread(thread_id);
                if let Some(pane) = self.threads.sidebars.get_mut(&Some(thread_id)) {
                    pane.clear_files();
                }
                self.chat_widget.reset_after_prompt_revert(reverted.thread.path, &retained_turns);
                self.ensure_thread_channel(thread_id).store.lock().await
                    .set_session(session, retained_turns);
                self.activate_thread_channel(thread_id).await;
                // Apply the trim after any transcript inserts produced by shutdown notifications.
                // The existing reset barrier keeps terminal input blocked until then.
                self.pending_thread_switch_resets += 1;
                self.app_event_tx.send(AppEvent::FinishPromptRevert {
                    thread_id, nth_user_message,
                });
            }
            AppEvent::FinishPromptRevert { thread_id, nth_user_message } => {
                self.pending_thread_switch_resets -= 1;
                if self.chat_widget.thread_id() == Some(thread_id) {
                    if let Some(index) = crate::app_backtrack::nth_user_position(&self.transcript_cells, nth_user_message) {
                        self.transcript_cells.truncate(index);
                self.retain_native_history();
                    }
                    self.transcript_view = Default::default();
                    self.scrollback_has_older_history = app_server.has_older_history(thread_id);
                    self.deferred_history_lines.clear();
                    self.backtrack_render_pending = !tui.is_owned_screen();
                    // Input was blocked through the transcript reset. A queued Enter must
                    // not submit the prompt we just restored for editing.
                    self.finish_thread_input_drain(tui, ThreadTransition::PromptReverted(thread_id));
                }
            }
            AppEvent::BeginInitialHistoryReplayBuffer => {
                self.begin_initial_history_replay_buffer();
            }
            AppEvent::BeginThreadSwitchHistoryReplayBuffer => {
                for pane in self.threads.sidebars.values_mut() {
                    if let Some(files) = &mut pane.files {
                        files.scan = None;
                    }
                }
                self.begin_thread_switch_history_replay_buffer();
            }
            AppEvent::ResetTranscriptForThreadSwitch => {
                self.reset_for_thread_switch(tui)?;
                self.pending_thread_switch_resets -= 1;
            }
            AppEvent::ThreadReplayFinished(id) => {
                self.pending_thread_switch_resets -= 1;
                let finished_current_replay = self.pending_thread_switch_resets == 0
                    && self.current_displayed_thread_id() == Some(id);
                if finished_current_replay {
                    self.resume_visible_history(app_server, id);
                }
                // Keys typed against the old frame must not answer the newly revealed modal.
                self.startup_protected_input_boundary |=
                    finished_current_replay && self.chat_widget.has_active_modal();
                if finished_current_replay && let Some(before_replay) = self.before_replay.take()
                {
                    let replay_may_have_output = match self.threads.thread_event_channels.get(&id) {
                        Some(channel) => channel.store.lock().await.replay_may_have_output,
                        None => true,
                    };
                    self.transcript_view = before_replay;
                    let thread_view = self.thread_views.current_mut();
                    thread_view.transcript_view.restore_after_replay(
                        &thread_view.transcript_cells,
                        replay_may_have_output,
                        thread_view.chat_widget.active_cell_transcript_key(),
                    );
                    self.scrollback_has_older_history = app_server.has_older_history(id);
                    if self.transcript_view.history == TranscriptHistoryState::LoadingOlder
                        && app_server.pending_older_history_cursor(id).is_none()
                    {
                        self.transcript_view.history = if self.scrollback_has_older_history {
                            TranscriptHistoryState::Partial
                        } else {
                            TranscriptHistoryState::Complete
                        };
                    }
                    tui.frame_requester().schedule_frame();
                }
                if finished_current_replay && self.chooser_focus().is_some()
                {
                    self.refresh_sidebar_files(app_server, id).await;
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::FocusParentAfterAgentReplay { parent, agent } => {
                if self.pending_thread_switch_resets == 0 && self.displayed_docked_agent() == Some((parent, agent)) {
                    // Keep sidebar navigation futures out of the dispatcher's stack frame.
                    // The same poll frame also drives stack-sensitive /side transitions.
                    Box::pin(self.select_agent_thread(tui, app_server, parent)).await?;
                }
            }
            AppEvent::SidePanePressAfterReplay { peer, thread_id, area, mut press, draft_cursor } => {
                if self.pending_thread_switch_resets == 0
                    && self.current_displayed_thread_id() == Some(thread_id)
                    && self.conversation_focus_available(tui)
                {
                    let size = tui.prepare_draw_size()?;
                    if let Some(panes) = side_pane::layout(self, tui, size.into()).filter(|panes| panes.passive_thread == peer) {
                        if let Some(cursor) = draft_cursor {
                            // The editor can reflow during the slide. Keep the original text position.
                            self.chat_widget.set_composer_cursor(cursor);
                        } else if panes.focused == area && self.transcript_view.press_uses_painted_rows(press, /*focusing*/ true) {
                            if press.modifiers.is_empty() && self.transcript_view.disclosure_hover_area((press.column, press.row).into()).is_some() {
                                self.sync_owned_transcript(area.width);
                            }
                            if self.handle_passive_transcript_event(tui, app_server, thread_id, &TuiEvent::Mouse(press)) {
                                return Ok(AppRunControl::Continue);
                            }
                        }
                        self.refresh_owned_transcript(tui)?;
                        if draft_cursor.is_some() {
                            let position = tui.terminal.last_known_cursor_pos;
                            press.column = position.x;
                            press.row = position.y;
                        } else if !self.conversation_frame.side_pane().is_some_and(|panes| panes.focused == area) {
                            return Ok(AppRunControl::Continue);
                        }
                        // Document clicks finish in the original pane. If restoring the composer
                        // moved a file under a plain press, the press can still start a selection.
                        if self.transcript_view.has_document_link_at((press.column, press.row).into()) {
                            let current = self.thread_views.current_mut();
                            current.transcript_view.handle_selection_mouse(press, &current.transcript_cells, /*patch_approval*/ None);
                            tui.frame_requester().schedule_frame();
                        } else {
                            self.handle_owned_transcript_event(tui, app_server, &TuiEvent::Mouse(press))?;
                        }
                    }
                }
            }
            AppEvent::ResetTranscriptForThreadSwitchPreservingScreen => {
                self.reset_transcript_state_after_clear();
                tui.clear_pending_history_lines();
                self.pending_thread_switch_resets -= 1;
            }
            AppEvent::CommitRealtimeTranscriptHistory => {
                for cell in self.chat_widget.take_realtime_transcript_history() {
                    self.insert_history_cell(tui, cell);
                }
            }
            AppEvent::FollowTranscript => {
                self.transcript_view.jump_to_latest();
                tui.frame_requester().schedule_frame();
            }
            AppEvent::InsertHistoryCell(mut cell) => {
                self.prepare_collab_history(app_server, cell.as_mut());
                self.insert_history_cell(tui, cell);
            }
            AppEvent::InsertRecoveredHistoryCell { cell, order } => {
                self.insert_recovered_history_cell(tui, cell, &order);
            }
            AppEvent::CompleteBackgroundCommand(cell) => self.complete_background_command(tui, cell),
            AppEvent::TurnTipReady { thread_id, turn_id } => {
                self.threads.turn_tips.ready(thread_id, &turn_id, self.thread_views.current_mut().transcript_cells.last());
                tui.frame_requester().schedule_frame();
            }
            AppEvent::EndInitialHistoryReplayBuffer => {
                self.scrollback_has_older_history = self
                    .chat_widget
                    .thread_id()
                    .is_some_and(|thread_id| app_server.has_older_history(thread_id));
                if tui.is_owned_screen() {
                    self.transcript_view.history = if self.scrollback_has_older_history { TranscriptHistoryState::Partial } else { TranscriptHistoryState::Complete };
                }
                self.finish_initial_history_replay_buffer(tui);
                if self.pending_thread_switch_resets == 0
                    && let Some(id) = self.current_displayed_thread_id()
                {
                    self.resume_visible_history(app_server, id);
                }
            }
            event @ (AppEvent::ConsolidateAgentMessage { .. }
                | AppEvent::DiscardCloudFragment { .. }
                | AppEvent::CorrectFlushedAgentMessage { .. }
                | AppEvent::ConsolidateProposedPlan(_)) => self.apply_stream_event(tui, event)?,
            AppEvent::StartCommitAnimation => {
                self.commit_animation.get_or_insert_with(|| {
                    let mut interval = tokio::time::interval_at(
                        tokio::time::Instant::now() + COMMIT_ANIMATION_TICK,
                        COMMIT_ANIMATION_TICK,
                    );
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    interval
                });
            }
            AppEvent::StopCommitAnimation => {
                self.commit_animation = None;
            }
            AppEvent::Exit(mode)
                if matches!(self.app_server_target, AppServerTarget::Embedded)
                    && (self.threads.overview.threads.iter().any(|(id, thread)| {
                        (mode == ExitMode::Immediate
                            || Some(*id) != self.current_displayed_thread_id()
                            || self.agents_overview_has_focus())
                            && matches!(thread.as_ref().map(|t| &t.status), Some(ThreadStatus::Active { .. }))
                    }) || self.running_side_thread_id().await.is_some()) =>
            {
                self.chat_widget.show_selection_view(SelectionViewParams {
                    title: Some("Quit and stop running sessions?".into()),
                    subtitle: Some("Quitting this TUI will stop its running sessions.".into()),
                    items: vec![
                        SelectionItem {
                            name: "Stay in Codex".into(),
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                        SelectionItem {
                            name: "Stop sessions and quit".into(),
                            actions: vec![Box::new(move |tx| {
                                tx.send(AppEvent::ConfirmedEmbeddedExit(mode))
                            })],
                            dismiss_on_select: true,
                            ..Default::default()
                        },
                    ],
                    ..SelectionViewParams::confirmation()
                });
            }
            AppEvent::Exit(mode) | AppEvent::ConfirmedEmbeddedExit(mode) => {
                if matches!(mode, ExitMode::ShutdownFirst | ExitMode::ShutdownAfterInterrupt) {
                    self.show_shutdown_feedback(tui)?;
                }
                return Ok(self.handle_exit_mode(app_server, mode).await);
            }
            AppEvent::RunningTaskExit { action, thread_id } => match action {
                RunningTaskExitAction::RunInBackground => {
                    return Ok(self.handle_exit_mode(app_server, ExitMode::Immediate).await);
                }
                RunningTaskExitAction::CancelTask => {
                    if self.chat_widget.thread_id() == Some(thread_id)
                        && self.chat_widget.is_agent_turn_running()
                        && self.chat_widget.submit_op(AppCommand::interrupt())
                    {
                        self.chat_widget.pause_active_goal_for_interrupt();
                    } else if self.threads.side_threads.contains_key(&thread_id)
                        && let Err(error) = self
                            .try_submit_active_thread_op_via_app_server(
                                app_server,
                                thread_id,
                                &AppCommand::interrupt(),
                            )
                            .await
                    {
                        self.chat_widget
                            .add_error_message(format!("Failed to interrupt task: {error}"));
                    }
                }
                RunningTaskExitAction::Exit => {
                    if self.chat_widget.thread_id() == Some(thread_id)
                        && self.chat_widget.is_active_goal_turn_running()
                        && let Err(error) = app_server
                            .thread_goal_set(
                                thread_id,
                                /*objective*/ None,
                                Some(codex_app_server_protocol::ThreadGoalStatus::Paused),
                                /*token_budget*/ None,
                            )
                            .await
                    {
                        self.chat_widget
                            .add_error_message(format!("Failed to pause task goal: {error}"));
                        return Ok(AppRunControl::Continue);
                    }
                    let turn_id = self
                        .active_turn_id_for_thread(thread_id)
                        .await
                        .unwrap_or_default();
                    match app_server.turn_interrupt(thread_id, turn_id).await {
                        Ok(()) => {
                            self.app_event_tx
                                .send(AppEvent::Exit(ExitMode::ShutdownAfterInterrupt));
                        }
                        Err(error) => {
                            self.chat_widget
                                .add_error_message(format!("Failed to interrupt task: {error}"));
                        }
                    }
                }
            },
            AppEvent::Logout => match app_server.logout_account().await {
                Ok(()) => {
                    self.show_shutdown_feedback(tui)?;
                    return Ok(self
                        .handle_exit_mode(app_server, ExitMode::ShutdownFirst)
                        .await);
                }
                Err(err) => {
                    tracing::error!("failed to logout: {err}");
                    self.chat_widget
                        .add_error_message(format!("Logout failed: {err}"));
                }
            },
            AppEvent::FatalExitRequest(message) => {
                return Ok(AppRunControl::Exit(ExitReason::Fatal(message)));
            }
            AppEvent::ImagesPrepared(id) => {
                self.chat_widget.on_images_prepared(id);
            }
            AppEvent::CodexOp(AppCommand::ListSkills { .. }) if self.active_thread_id().is_none() => {}
            AppEvent::CodexOp(AppCommand::ListSkills { force_reload, .. })
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud =>
            {
                if force_reload {
                    self.refresh_cloud_account_skills(app_server);
                } else {
                    self.preload_cloud_account_skills(app_server);
                }
            }
            AppEvent::CodexOp(AppCommand::ListSkills { cwd, force_reload: true })
                if self.awaiting_side_replay(tui)
                    && let Some(thread_id) = self.active_thread_id()
                    && self.side_pair_key(thread_id).is_some()
                    && !self.thread_unavailable(thread_id) =>
            {
                // Session replay refreshes skill metadata. Let focus paint while that RPC is pending.
                if &cwd == self.chat_widget.session_cwd() {
                    let request_id = Uuid::new_v4();
                    app_server.pending_side_skills_refresh = Some(request_id);
                    let rpc_id = app_server.next_request_id();
                    let request_handle = app_server.request_handle();
                    let app_event_tx = self.app_event_tx.clone();
                    tokio::spawn(async move {
                        let result = background_requests::fetch_skills_list(
                            request_handle,
                            rpc_id,
                            SkillsListParams { cwds: vec![cwd.to_path_buf()], force_reload: true },
                        )
                        .await
                        .map_err(|err| format!("{err:#}"));
                        app_event_tx.send(AppEvent::SideReplaySkillsLoaded {
                            request_id, thread_id, cwd, result,
                        });
                    });
                }
            }
            // The archive worker owns the bounded stop even if the app queue wins the race.
            AppEvent::CodexOp(AppCommand::RealtimeConversationStop { thread_id })
                if self.threads.overview.voice_stop == Some(thread_id) => {}
            AppEvent::CodexOp(mut op) => {
                if let AppCommand::OverrideTurnContext {
                    cwd,
                    approval_policy,
                    approvals_reviewer,
                    permission_profile,
                    active_permission_profile,
                    ..
                } = &op
                    && (cwd.is_some()
                        || approval_policy.is_some()
                        || approvals_reviewer.is_some()
                        || permission_profile.is_some()
                        || active_permission_profile.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                if self.active_thread_id() == self.chat_widget.thread_id() {
                    if matches!(&op, AppCommand::UserTurn { .. })
                        && self.chat_widget.defer_pending_turn_for_luna_reserve()
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    self.chat_widget
                        .apply_reserve_fallback_to_pending_turn(&mut op);
                }
                let is_user_turn = matches!(&op, AppCommand::UserTurn { .. });
                let is_realtime_stop = matches!(&op, AppCommand::RealtimeConversationStop { .. });
                let voice_thread = op.realtime_thread_id();
                let realtime_speech_delivery_id = match &op {
                    AppCommand::RealtimeConversationSpeech { delivery_id, .. } => {
                        Some(*delivery_id)
                    }
                    _ => None,
                };
                if is_user_turn {
                    let screen_size = tui.prepare_draw_size()?;
                    self.handle_draw_pre_render(tui, screen_size)?;
                    if self.transcript_reflow.has_pending_reflow() {
                        self.transcript_reflow.schedule_immediate();
                        self.maybe_run_resize_reflow(tui, screen_size)?;
                    }
                    self.chat_widget.pre_draw_tick();
                    self.render_chat_widget_frame(tui, screen_size)?;
                }
                self.submission_widget(voice_thread).prepare_local_op_submission(&op);
                let result = if is_user_turn
                    && let Some(thread_id) = self.active_thread_id()
                    && let AppServerRequestHandle::Cloud(handle) = app_server.request_handle()
                {
                    let keys = self.keymap.chat.interrupt_turn.clone();
                    let submit_keys = self.keymap.composer.submit.clone();
                    let queue_keys = self.keymap.composer.queue.clone();
                    let thread = thread_id.to_string();
                    let cancel = async {
                        handle.wait_for_skill_download(&thread).await;
                        tui.input_stream().wait_for_cancel(
                            |key| keys.is_pressed(key) && handle.cancel_skill_download(&thread),
                            |key| submit_keys.is_pressed(key) || queue_keys.is_pressed(key),
                        ).await;
                    };
                    let mut submit = Box::pin(self.submit_active_thread_op(app_server, op));
                    tokio::select! {
                        result = &mut submit => result,
                        () = cancel => {
                            // Let the normal rejection handler restore the unsent draft first.
                            let result = submit.await;
                            if self.active_turn_id_for_thread(thread_id).await.is_some() {
                                Box::pin(self.submit_active_thread_op(app_server, AppCommand::Interrupt)).await?;
                            }
                            result
                        }
                    }
                } else {
                    Box::pin(self.submit_active_thread_op(app_server, op)).await
                };
                if let Err(err) = result {
                    let chat_widget = self.submission_widget(voice_thread);
                    if let Some(delivery_id) = realtime_speech_delivery_id {
                        chat_widget.restore_undelivered_realtime_speech(delivery_id);
                    }
                    if is_realtime_stop && chat_widget.thread_id() == voice_thread {
                        chat_widget.record_realtime_failure(
                            crate::chatwidget::RealtimeFailureCause::AppServerRequest,
                        );
                    }
                    if (voice_thread.is_none() || app_server.backend_id() == self.selected_backend_id())
                        && self.recover_transport_error(&err)
                    {
                        return Ok(AppRunControl::Continue);
                    }
                    let chat_widget = self.submission_widget(voice_thread);
                    let unsupported_permissions = err
                        .downcast_ref::<UnsupportedLegacyPermissionProfile>()
                        .is_some();
                    if unsupported_permissions {
                        chat_widget
                            .set_queue_autosend_suppressed(/*suppressed*/ true);
                    }
                    let handled = is_user_turn
                        && (matches!(
                            err.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Server { method, .. })
                                if method == "turn/start"
                        ) || unsupported_permissions)
                        && chat_widget
                            .handle_turn_start_rejection(format!("Failed to start turn: {err:#}"));
                    if voice_thread.is_some() {
                        let message = format!("Voice conversation failed: {err:#}");
                        if is_realtime_stop {
                            if chat_widget.thread_id() == voice_thread {
                                chat_widget.on_realtime_stop_request_error(message);
                            }
                        } else {
                            chat_widget.on_realtime_error(
                                message,
                                crate::chatwidget::RealtimeFailureCause::AppServerRequest,
                            );
                        }
                        tracing::error!(error = ?err, "realtime conversation request failed");
                    } else if handled {
                        tracing::error!(error = ?err, "failed to start turn through app server");
                    } else {
                        return Err(err);
                    }
                }
            }
            AppEvent::ConfirmSafetyBufferedRetry {
                thread_id,
                turn_id,
                model,
                turn,
                prompt,
            } => {
                self.chat_widget
                    .confirm_safety_buffered_retry(thread_id, turn_id, model, turn, prompt);
            }
            AppEvent::RetrySafetyBufferedTurn {
                thread_id,
                turn_id,
                model,
                turn,
                prompt,
            } => {
                self.retry_safety_buffered_turn(
                    tui,
                    app_server,
                    super::safety_buffering::SafetyBufferedRetry {
                        thread_id,
                        turn_id,
                        model,
                        turn,
                        prompt,
                    },
                )
                .await;
            }
            AppEvent::ContinueSafetyRecourse {
                thread_id,
                turn_id,
                prompt,
            } => {
                super::safety_recourse::continue_with_rewrite(
                    self, tui, app_server, thread_id, turn_id, prompt,
                )
                .await;
            }
            AppEvent::AppendMessageHistoryEntry { thread_id, text } => {
                self.append_message_history_entry(thread_id, text);
            }
            AppEvent::SyncThreadGitBranch {
                thread_id,
                branch,
                cwd: _cwd,
            } => {
                if let Err(err) = app_server
                    .thread_metadata_update_branch(thread_id, branch)
                    .await
                {
                    tracing::warn!("failed to sync thread git branch from directive: {err}");
                }
            }
            AppEvent::LookupMessageHistoryEntry {
                thread_id,
                offset,
                log_id,
            } => {
                self.lookup_message_history_entry(thread_id, offset, log_id)
                    .await?;
            }
            AppEvent::LookupMessageHistoryBatch {
                thread_id,
                cursor,
                log_id,
            } => {
                self.lookup_message_history_batch(thread_id, cursor, log_id)
                    .await?;
            }
            AppEvent::ApproveRecentAutoReviewDenial { thread_id, id } => {
                self.chat_widget
                    .approve_recent_auto_review_denial(thread_id, id);
            }
            AppEvent::SubmitThreadOp { thread_id, op } => {
                self.submit_thread_op(app_server, thread_id, op).await?;
            }
            AppEvent::ThreadHistoryEntryResponse { thread_id, event } => {
                self.enqueue_thread_history_entry_response(thread_id, event)
                    .await?;
            }
            AppEvent::OpenDiff { thread_id, cwd } => {
                if thread_id == self.chat_widget.thread_id() && &cwd == self.chat_widget.session_cwd() {
                    Box::pin(self.open_diff(tui, app_server, thread_id, cwd)).await?;
                }
            }
            AppEvent::SidebarDiffLoaded { request, text } => {
                self.finish_sidebar_diff(tui, app_server.backend_id(), request, text).await;
            }
            AppEvent::OpenOrganizationAnnouncement { body } => {
                tui.enter_alt_screen()?;
                self.overlay = Some(Overlay::new_static_with_lines(
                    body.lines().map(|line| ratatui::text::Line::from(line.to_owned())).collect(),
                    "Organization announcement".to_string(),
                    self.keymap.pager.clone(),
                ));
                tui.frame_requester().schedule_frame();
            }
            AppEvent::DiffResult { thread_id, cwd, text } => {
                if thread_id != self.chat_widget.thread_id() || &cwd != self.chat_widget.session_cwd() {
                    return Ok(AppRunControl::Continue);
                }
                // Enter alternate screen using TUI helper and build pager lines
                let _ = tui.enter_alt_screen();
                let pager_lines: Vec<ratatui::text::Line<'static>> = if text.trim().is_empty() {
                    vec!["No changes detected.".italic().into()]
                } else {
                    text.lines().map(ansi_escape_line).collect()
                };
                self.overlay = Some(Overlay::new_static_with_lines(
                    pager_lines,
                    "D I F F".to_string(),
                    self.keymap.pager.clone(),
                ));
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenAppLink {
                app_id,
                title,
                description,
                instructions,
                url,
                is_installed,
                is_enabled,
            } => {
                self.chat_widget
                    .open_app_link_view(crate::bottom_pane::AppLinkViewParams {
                        app_id,
                        title,
                        description,
                        instructions,
                        url,
                        is_installed,
                        is_enabled,
                        suggest_reason: None,
                        suggestion_type: None,
                        elicitation_target: None,
                    });
            }
            AppEvent::AccountEmailLoaded { request_id, email, workspace, plan_type, chatgpt_identity } => {
                if let Some(request) = self.account_email_request_id.take_if(|r| r.id == request_id)
                    && request.backend_id == app_server.backend_id()
                {
                    app_server.chatgpt_identity = chatgpt_identity;
                    let selected = self.thread_views.current_key();
                    for (key, widget) in self.displayed_backend_editors(request.backend_id) {
                        if widget.quota_provider_id() == request.provider_id
                            && widget.config_ref().model_providers.get(&request.provider_id) == request.provider.as_ref()
                            && (key == selected || (request.uses_openai_auth && widget.requires_openai_auth))
                        {
                            widget.on_account_email_loaded(email.clone(), workspace.clone(), plan_type);
                        }
                    }
                }
            }
            AppEvent::SecuritySetupLoaded { request_id, identity, notice } => {
                tracing::debug!(current = request_id == self.chat_widget.security_setup_request_id, "handling security setup notice");
                if request_id == self.chat_widget.security_setup_request_id {
                    self.chat_widget.show_security_setup(identity, notice);
                }
            }
            AppEvent::OpenUrlInBrowser { url } => {
                self.open_url_in_browser(url);
            }
            AppEvent::OpenDesktopThread { thread_id } => {
                self.open_desktop_thread(thread_id);
            }
            AppEvent::PetSelected { pet_id } => {
                self.handle_pet_selected(tui, pet_id);
            }
            AppEvent::PetDisabled => {
                self.handle_pet_disabled(tui).await;
            }
            AppEvent::PetPreviewRequested { pet_id } => {
                self.chat_widget.start_pet_picker_preview(pet_id);
            }
            AppEvent::PetPreviewLoaded { request_id, result } => {
                self.handle_pet_preview_loaded(tui, request_id, result);
            }
            AppEvent::PetSelectionLoaded {
                request_id,
                pet_id,
                result,
            } => {
                return self
                    .handle_pet_selection_loaded(tui, request_id, pet_id, result)
                    .await;
            }
            AppEvent::ConfiguredPetLoaded {
                generation,
                pet_id,
                result,
            } => {
                self.handle_configured_pet_loaded(tui, generation, pet_id, result);
            }
            AppEvent::RefreshConnectors { force_refetch } => {
                self.chat_widget.refresh_connectors(force_refetch);
            }
            AppEvent::FetchConnectorsList {
                force_refetch,
                generation,
            } => {
                if generation == self.chat_widget.connector_scope_generation() {
                    self.fetch_connectors_list(app_server, force_refetch);
                }
            }
            AppEvent::FetchInstalledConnectorMentions {
                force_refresh,
                generation,
            } => {
                if generation == self.chat_widget.connector_scope_generation() {
                    self.fetch_installed_connector_mentions(app_server, force_refresh, generation);
                }
            }
            AppEvent::PluginInstallAuthAdvance { refresh_connectors } => {
                if refresh_connectors {
                    self.chat_widget.refresh_connectors(/*force_refetch*/ true);
                }
                self.chat_widget.advance_plugin_install_auth_flow();
            }
            AppEvent::PluginInstallAuthAbandon => {
                self.chat_widget.abandon_plugin_install_auth_flow();
            }
            AppEvent::CheckPlugins { thread_id, request_id } => {
                // A global catalog can have entries even when this project disables plugins.
                let (tx, rx) = tokio::sync::oneshot::channel();
                crate::experimental_features::fetch(
                    app_server.request_handle(), Some(thread_id), format!("tui-plugins-{thread_id}"), tx,
                );
                let sender = self.chat_widget.event_sender().clone();
                tokio::spawn(async move {
                    let enabled = rx.await
                        .unwrap_or_else(|_| Err("Plugin check was interrupted".to_string()))
                        .map(|features| features.iter()
                            .find(|feature| feature.name == Feature::Plugins.key())
                            .is_none_or(|feature| feature.enabled));
                    sender.send(AppEvent::PluginsChecked { request_id, enabled });
                });
            }
            AppEvent::PluginsChecked { request_id, enabled } => {
                self.chat_widget.on_plugins_checked(request_id, enabled);
            }
            AppEvent::FetchPluginsList { cwd } => {
                self.fetch_plugins_list(app_server, cwd);
            }
            AppEvent::FetchHooksList { target } => {
                self.fetch_hooks_list(app_server, target);
            }
            AppEvent::OpenMarketplaceAddPrompt => {
                self.chat_widget.open_marketplace_add_prompt();
            }
            AppEvent::OpenMarketplaceAddLoading { source } => {
                self.chat_widget.open_marketplace_add_loading_popup(&source);
            }
            AppEvent::OpenMarketplaceRemoveConfirm {
                marketplace_name,
                marketplace_display_name,
            } => {
                self.chat_widget.open_marketplace_remove_confirmation(
                    marketplace_name,
                    marketplace_display_name,
                );
            }
            AppEvent::OpenMarketplaceRemoveLoading {
                marketplace_display_name,
            } => {
                self.chat_widget
                    .open_marketplace_remove_loading_popup(&marketplace_display_name);
            }
            AppEvent::OpenMarketplaceUpgradeLoading { marketplace_name } => {
                self.chat_widget
                    .open_marketplace_upgrade_loading_popup(marketplace_name.as_deref());
            }
            AppEvent::OpenPluginDetailLoading {
                plugin_display_name,
            } => {
                self.chat_widget
                    .open_plugin_detail_loading_popup(&plugin_display_name);
            }
            AppEvent::OpenPluginInstallLoading {
                plugin_display_name,
            } => {
                self.chat_widget
                    .open_plugin_install_loading_popup(&plugin_display_name);
            }
            AppEvent::OpenPluginUninstallLoading {
                plugin_display_name,
            } => {
                self.chat_widget
                    .open_plugin_uninstall_loading_popup(&plugin_display_name);
            }
            AppEvent::PluginsLoaded { generation, .. }
            | AppEvent::PluginMentionsLoaded { generation, .. }
            | AppEvent::PluginRemoteSectionsLoaded { generation, .. }
                if generation != self.chat_widget.plugin_account_generation => {}
            AppEvent::PluginsLoaded { cwd, result, .. } => {
                self.chat_widget.on_plugins_loaded(cwd, result);
            }
            AppEvent::OpenPluginsList { cwd, response } => {
                self.chat_widget.open_plugins_list(cwd, response);
            }
            AppEvent::PluginRemoteSectionsLoaded {
                cwd,
                marketplaces,
                section_errors,
                ..
            } => {
                self.chat_widget.on_plugin_remote_sections_loaded(
                    cwd,
                    marketplaces,
                    section_errors,
                );
            }
            AppEvent::HooksLoaded { target, result } => {
                self.chat_widget.on_hooks_loaded(target, result);
            }
            AppEvent::FetchMarketplaceAdd { cwd, source } => {
                self.fetch_marketplace_add(app_server, cwd, source);
            }
            AppEvent::FetchMarketplaceUpgrade {
                cwd,
                marketplace_name,
            } => {
                self.fetch_marketplace_upgrade(app_server, cwd, marketplace_name);
            }
            AppEvent::MarketplaceAddLoaded {
                owner,
                cwd,
                source,
                result,
            } => {
                let add_succeeded = result.is_ok();
                if add_succeeded {
                    self.refresh_parked_plugin_inventory(owner);
                }
                self.chat_widget
                    .on_marketplace_add_loaded(cwd.clone(), source, result);
                if add_succeeded && self.chat_widget.config_ref().cwd.as_path() == cwd.as_path() {
                    self.fetch_plugins_list(app_server, cwd);
                }
            }
            AppEvent::MarketplaceUpgradeLoaded { owner, cwd, result } => {
                let marketplace_contents_changed =
                    matches!(&result, Ok(response) if !response.upgraded_roots.is_empty());
                if marketplace_contents_changed {
                    self.refresh_parked_plugin_inventory(owner);
                    self.refresh_plugin_mentions_after_config_write();
                }
                self.chat_widget
                    .on_marketplace_upgrade_loaded(cwd.clone(), result);
                if self.chat_widget.config_ref().cwd.as_path() == cwd.as_path() {
                    self.fetch_plugins_list(app_server, cwd);
                }
            }
            AppEvent::FetchMarketplaceRemove {
                cwd,
                marketplace_name,
                marketplace_display_name,
            } => {
                self.fetch_marketplace_remove(
                    app_server,
                    cwd,
                    marketplace_name,
                    marketplace_display_name,
                );
            }
            AppEvent::MarketplaceRemoveLoaded {
                owner,
                cwd,
                marketplace_name,
                marketplace_display_name,
                result,
            } => {
                let remove_succeeded = result.is_ok();
                if remove_succeeded {
                    self.refresh_parked_plugin_inventory(owner);
                }
                self.chat_widget.on_marketplace_remove_loaded(
                    cwd.clone(),
                    marketplace_name,
                    marketplace_display_name,
                    result,
                );
                if remove_succeeded && self.chat_widget.config_ref().cwd.as_path() == cwd.as_path()
                {
                    self.refresh_plugin_mentions_after_config_write();
                    self.fetch_plugins_list(app_server, cwd);
                }
            }
            AppEvent::FetchPluginDetail { cwd, params } => {
                self.fetch_plugin_detail(app_server, cwd, params);
            }
            AppEvent::PluginDetailLoaded { cwd, result } => {
                self.chat_widget.on_plugin_detail_loaded(cwd, result);
            }
            AppEvent::FetchPluginInstall {
                cwd,
                location,
                plugin_name,
                plugin_display_name,
            } => {
                self.fetch_plugin_install(
                    app_server,
                    cwd,
                    location,
                    plugin_name,
                    plugin_display_name,
                );
            }
            AppEvent::FetchPluginUninstall {
                cwd,
                plugin_id,
                plugin_display_name,
            } => {
                self.fetch_plugin_uninstall(app_server, cwd, plugin_id, plugin_display_name);
            }
            AppEvent::SetPluginEnabled {
                cwd,
                plugin_id,
                enabled,
            } => {
                self.set_plugin_enabled(app_server, cwd, plugin_id, enabled);
            }
            AppEvent::PluginInstallLoaded {
                owner,
                cwd,
                location,
                plugin_name,
                plugin_display_name,
                result,
            } => {
                let install_succeeded = result.is_ok();
                if install_succeeded {
                    self.refresh_parked_plugin_inventory(owner);
                    self.refresh_plugin_mentions_after_config_write();
                }
                let should_refresh_plugin_detail = self.chat_widget.on_plugin_install_loaded(
                    cwd.clone(),
                    location.clone(),
                    plugin_name.clone(),
                    plugin_display_name,
                    result,
                );
                if install_succeeded && self.chat_widget.config_ref().cwd.as_path() == cwd.as_path()
                {
                    self.fetch_plugins_list(app_server, cwd.clone());
                    if should_refresh_plugin_detail {
                        let (marketplace_path, remote_marketplace_name) =
                            location.into_request_params();
                        self.fetch_plugin_detail(
                            app_server,
                            cwd,
                            PluginReadParams {
                                marketplace_path,
                                remote_marketplace_name,
                                plugin_name,
                            },
                        );
                    }
                }
            }
            AppEvent::PluginEnabledSet {
                owner,
                cwd,
                plugin_id,
                enabled,
                result,
            } => {
                if result.is_ok() {
                    self.refresh_parked_plugin_inventory(owner);
                }
                let queued_enabled = self
                    .pending_plugin_enabled_writes
                    .get_mut(&plugin_id)
                    .and_then(Option::take);
                let should_apply_result = if let Some(queued_enabled) = queued_enabled
                    && (result.is_err() || queued_enabled != enabled)
                {
                    self.spawn_plugin_enabled_write(
                        app_server,
                        cwd.clone(),
                        plugin_id.clone(),
                        queued_enabled,
                    );
                    false
                } else {
                    true
                };
                if should_apply_result {
                    self.pending_plugin_enabled_writes.remove(&plugin_id);
                    let update_succeeded = result.is_ok();
                    if update_succeeded {
                        self.refresh_plugin_mentions_after_config_write();
                    }
                    self.chat_widget
                        .on_plugin_enabled_set(cwd, plugin_id, enabled, result);
                }
            }
            AppEvent::FetchMcpInventory { detail, thread_id } => {
                self.fetch_mcp_inventory(app_server, detail, thread_id);
            }
            AppEvent::FetchMcpServerNames { request_id, environment_id } => {
                self.fetch_mcp_server_names(app_server, request_id, environment_id);
            }
            AppEvent::McpServerNamesLoaded { request_id, names } => {
                self.chat_widget.on_mcp_server_names(request_id, names);
            }
            AppEvent::StartMcpLogin { name, environment_id, thread_id } => {
                if self.pending_mcp_login_start.is_some() {
                    self.chat_widget.add_info_message(
                        "MCP sign-in is starting. Wait for it to finish before trying again.".to_string(),
                        /*hint*/ None,
                    );
                    return Ok(AppRunControl::Continue);
                }
                let request_id = format!("mcp-login-{}", uuid::Uuid::new_v4());
                self.pending_mcp_login_start = Some(PendingMcpLoginStart {
                    request_id: request_id.clone(),
                    name: name.clone(),
                    environment_id: environment_id.clone(),
                    thread_id,
                    completions: Vec::new(),
                });
                self.start_mcp_login(app_server, request_id, name, environment_id, thread_id);
            }
            AppEvent::McpLoginStarted { request_id, result } => {
                if let Some(pending) = self
                    .pending_mcp_login_start
                    .take_if(|pending| pending.request_id == request_id)
                {
                    match result {
                        Ok(response) => {
                            // Replace this target's old attempt, not another environment's
                            // login to a server with the same name.
                            if let Some(login_id) = response.login_id.as_ref() {
                                let target = (pending.name.clone(), pending.environment_id);
                                self.active_mcp_login_ids.retain(|_, current| current != &target);
                                self.active_mcp_login_ids
                                    .insert(login_id.clone(), target);
                            }
                            let completed = pending.completions.iter().any(|completion| {
                                completion.login_id == response.login_id
                                    && completion.name == pending.name
                            });
                            if !completed {
                                self.open_url_in_browser(response.authorization_url);
                            }
                        }
                        Err(error) => {
                            self.enqueue_thread_notification(
                                pending.thread_id,
                                ServerNotification::McpServerOauthLoginCompleted(
                                    codex_app_server_protocol::McpServerOauthLoginCompletedNotification {
                                        name: pending.name,
                                        thread_id: Some(pending.thread_id.to_string()),
                                        login_id: None,
                                        success: false,
                                        error: Some(error),
                                    },
                                ),
                            ).await?;
                        }
                    }
                    // A rejected start leaves the old attempt current. A successful replacement
                    // has changed its ID, so the old cancellation is discarded here.
                    for completion in pending.completions {
                        if let Some(login_id) = &completion.login_id
                            && self.active_mcp_login_ids.remove(login_id).is_none()
                        {
                            continue;
                        }
                        if let Some(thread_id) = completion.thread_id.as_deref()
                            .and_then(|id| ThreadId::from_string(id).ok())
                        {
                            self.enqueue_thread_notification(
                                thread_id,
                                ServerNotification::McpServerOauthLoginCompleted(completion),
                            ).await?;
                        }
                    }
                }
            }
            AppEvent::McpInventoryLoaded {
                result,
                detail,
                thread_id,
            } => {
                self.handle_mcp_inventory_result(result, detail, thread_id);
            }
            AppEvent::SideReplaySkillsLoaded { request_id, thread_id, cwd, result } => {
                if app_server.pending_side_skills_refresh == Some(request_id) {
                    app_server.pending_side_skills_refresh = None;
                    if !self.awaiting_side_replay(tui)
                        && self.current_displayed_thread_id() == Some(thread_id)
                        && self.chat_widget.session_cwd() == &cwd
                    {
                        self.handle_skills_list_result(
                            result.map_err(|err| color_eyre::eyre::eyre!(err)),
                            "failed to refresh skills",
                        );
                    }
                }
            }
            AppEvent::CloudAccountLoginChecked { backend, check_id, current } => {
                self.finish_cloud_login_check(backend, check_id, current);
            }
            AppEvent::CloudAccountAccessLost { backend } => {
                self.cloud_account_access_lost(backend);
            }
            AppEvent::CloudAccountSkillsLoaded { backend, request_id, result } => {
                self.finish_cloud_account_skills(backend, request_id, result);
            }
            AppEvent::SkillsListLoaded { result, .. } => {
                self.handle_skills_list_result(
                    result.map_err(|err| color_eyre::eyre::eyre!(err)),
                    "failed to load skills on startup",
                );
                self.skill_load_warnings.startup_complete = true;
            }
            AppEvent::StartFileSearch(query) => {
                app_server.task_search.cancel();
                self.file_search.on_user_query(query.clone());
                if let Some(thread_id) = self.active_thread_id()
                    && app_server.task_tools_available(thread_id)
                    && self.config.features.enabled(Feature::MentionsV2)
                {
                    let cwd = self
                        .thread_cwd(thread_id)
                        .await
                        .map(|cwd| cwd.to_path_buf())
                        .or_else(|| {
                            app_server
                                .remote_cwd_override()
                                .map(std::path::Path::to_path_buf)
                        })
                        .unwrap_or_else(|| self.config.cwd.to_path_buf());
                    let handle = app_server.request_handle();
                    app_server.task_search.spawn(
                        handle,
                        query,
                        thread_id,
                        cwd,
                        self.chat_widget.event_sender().clone(),
                    );
                }
            }
            AppEvent::FileSearchResult { query, matches } => {
                self.chat_widget.apply_file_search_result(query, matches);
            }
            AppEvent::TaskSearchResult {
                thread_id,
                query,
                matches,
            } => {
                if self.active_thread_id() == Some(thread_id)
                    && app_server.task_tools_available(thread_id)
                {
                    self.chat_widget.on_task_search_result(&query, matches);
                }
            }
            AppEvent::RefreshRateLimits { origin } => {
                // A queued recovery can outlive the chat's ChatGPT account.
                if origin != RateLimitRefreshOrigin::Recovery
                    || self.chat_widget.has_chatgpt_account()
                {
                    self.refresh_rate_limits(app_server, origin);
                }
            }
            AppEvent::ApplyBackendBannerFallback { thread_id } => {
                if self.active_thread_id() == Some(thread_id)
                    && self.chat_widget.thread_id() == Some(thread_id)
                {
                    self.apply_backend_banner_fallback(app_server).await;
                    if !self.rate_limit_refresh_state.has_pending_recovery() {
                        self.chat_widget.finish_rate_limit_recovery();
                    }
                    self.refresh_rate_limits(app_server, RateLimitRefreshOrigin::Periodic);
                }
            }
            AppEvent::RestoreBackgroundTerminals(thread_id) => {
                if self.chat_widget.thread_id() == Some(thread_id) {
                    let request_id = self.chat_widget.begin_background_terminal_restore();
                    let mut server = app_server.request_view();
                    let tx = self.chat_widget.event_sender().clone();
                    tokio::spawn(async move {
                        let terminals = server.list_background_terminals(thread_id).await.unwrap_or_default();
                        tx.send(AppEvent::BackgroundTerminalsLoaded { request_id, terminals });
                    });
                }
            }
            AppEvent::BackgroundTerminalsLoaded { request_id, terminals } => {
                self.chat_widget.restore_background_terminals(request_id, terminals);
            }
            AppEvent::RefreshThreadUsage {
                thread_id,
                request_id,
            } => {
                self.refresh_thread_usage(app_server, thread_id, request_id);
            }
            AppEvent::RefreshStatusLineWorkspaceHeadline { request_id } => {
                self.refresh_status_line_workspace_headline(app_server, request_id);
            }
            AppEvent::OpenThreadGoalMenu { thread_id } => {
                self.open_thread_goal_menu(app_server, thread_id).await;
            }
            AppEvent::OpenThreadGoalEditor { thread_id } => {
                self.open_thread_goal_editor(app_server, thread_id).await;
            }
            AppEvent::SetThreadGoalDraft {
                thread_id,
                draft,
                mode,
            } => {
                self.set_thread_goal_draft(app_server, thread_id, draft, mode)
                    .await;
            }
            AppEvent::SetThreadGoalStatus { thread_id, status } => {
                self.set_thread_goal_status(app_server, thread_id, status)
                    .await;
            }
            AppEvent::ClearThreadGoal { thread_id } => {
                self.clear_thread_goal(app_server, thread_id).await;
            }
            AppEvent::SendAddCreditsNudgeEmail { credit_type } => {
                if let Some(request_id) = self
                    .chat_widget
                    .start_add_credits_nudge_email_request(credit_type)
                {
                    self.send_add_credits_nudge_email(app_server, request_id, credit_type);
                }
            }
            AppEvent::AddCreditsNudgeEmailFinished { request_id, result } => {
                self.chat_widget
                    .finish_add_credits_nudge_email_request(request_id, result);
            }
            AppEvent::RateLimitsLoaded {
                request_id,
                origin,
                hard_stop_generation,
                source,
                result,
            } => {
                let target_matches = self.rate_limit_source().as_ref() == Some(&source);
                // An explicit lack of usage support is authoritative, subject to the same
                // ordering and thread checks as a successful spend read.
                let authoritative = matches!(
                    &result,
                    Ok(_) | Err(RateLimitReadError::UsageUnavailable)
                );
                let apply = match self.rate_limit_refresh_state.finish(
                    request_id,
                    hard_stop_generation,
                    self.rate_limit_hard_stop_generation,
                    if target_matches && authoritative {
                        RateLimitReadStatus::Succeeded
                    } else {
                        RateLimitReadStatus::Failed
                    },
                ) {
                    RateLimitRefreshOutcome::Apply => true,
                    RateLimitRefreshOutcome::Ignore => false,
                    RateLimitRefreshOutcome::RefreshRecovery => {
                        // Start in this account's event turn; a queued refresh could cross an account change.
                        self.refresh_rate_limits(app_server, RateLimitRefreshOrigin::Recovery);
                        false
                    }
                };
                let accepted = apply && result.is_ok();
                match result {
                Ok(response) => {
                    let rate_limit_reset_credits = response.rate_limit_reset_credits.clone();
                    let snapshots = match source {
                        RateLimitSource::Provider { .. } if accepted => {
                            self.chat_widget.on_provider_usage_read(&response.rate_limits);
                            Vec::new()
                        }
                        RateLimitSource::Account if accepted => {
                            self.chat_widget.apply_usage_notice_read(request_id);
                            self.chat_widget.update_backend_banner(&response);
                            self.apply_backend_banner_fallback(app_server).await;
                            let snapshots = app_server_rate_limit_snapshots(response);
                            // The account can outlive the popup or chat that requested this read.
                            for snapshot in &snapshots {
                                self.chat_widget.observe_quota_plan(snapshot);
                            }
                            snapshots
                        }
                        RateLimitSource::Account | RateLimitSource::Provider { .. } => Vec::new(),
                    };
                    match origin {
                        RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::Periodic => {
                            for snapshot in snapshots {
                                self.chat_widget.on_rate_limit_snapshot(Some(snapshot));
                            }
                        }
                        RateLimitRefreshOrigin::StartupPrefetch {
                            reset_hint_request_id,
                        } => {
                            if self.chat_widget.finish_rate_limit_reset_hint_refresh(
                                reset_hint_request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            ) {
                                self.insert_pending_usage_output_if_ready(tui);
                            }
                            tui.frame_requester().schedule_frame();
                        }
                        RateLimitRefreshOrigin::ResetConsume { request_id } => {
                            self.chat_widget.finish_post_consume_reset_credits_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            );
                            tui.frame_requester().schedule_frame();
                        }
                        RateLimitRefreshOrigin::StatusCommand { request_id } => {
                            self.chat_widget.finish_status_rate_limit_refresh(request_id, snapshots);
                        }
                        RateLimitRefreshOrigin::UsageMenu { request_id } => {
                            self.chat_widget.finish_usage_menu_rate_limit_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                    .to_string()
                                }),
                            );
                        }
                        RateLimitRefreshOrigin::ResetPicker { request_id } => {
                            self.chat_widget.finish_rate_limit_reset_credits_refresh(
                                request_id,
                                snapshots,
                                rate_limit_reset_credits.ok_or_else(|| {
                                    "account/rateLimits/read response did not include rateLimitResetCredits"
                                        .to_string()
                                }),
                            );
                        }
                    }
                }
                Err(RateLimitReadError::UsageUnavailable) => {
                    if apply && let RateLimitSource::Provider { thread_id, .. } = source {
                        self.chat_widget.provider_usage_unavailable_for = Some(thread_id);
                    }
                    if let RateLimitRefreshOrigin::StatusCommand { request_id } = origin {
                        self.chat_widget.finish_status_rate_limit_refresh(request_id, Vec::new());
                    }
                }
                Err(RateLimitReadError::Failed(err)) => {
                    // A failed read is not authoritative recovery. Keep the last valid banner.
                    tracing::warn!("account/rateLimits/read failed during TUI refresh: {err}");
                    match origin {
                        RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::Periodic => {
                            // Re-evaluate snapshot age even when the backend cannot refresh it.
                            // This updates display freshness without authorizing model recovery.
                            self.chat_widget.refresh_status_surfaces();
                        },
                        RateLimitRefreshOrigin::StartupPrefetch {
                            reset_hint_request_id,
                        } => {
                            self.chat_widget.finish_rate_limit_reset_hint_refresh(
                                reset_hint_request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::ResetConsume { request_id } => {
                            self.chat_widget.finish_post_consume_reset_credits_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::StatusCommand { request_id } => {
                            self.chat_widget.finish_status_rate_limit_refresh(request_id, Vec::new());
                        }
                        RateLimitRefreshOrigin::UsageMenu { request_id } => {
                            self.chat_widget.finish_usage_menu_rate_limit_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                        RateLimitRefreshOrigin::ResetPicker { request_id } => {
                            self.chat_widget.finish_rate_limit_reset_credits_refresh(
                                request_id,
                                Vec::new(),
                                Err(err),
                            );
                        }
                    }
                }
                }
                if (accepted || matches!(
                    origin,
                    RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::ResetConsume { .. }
                )) && !self.rate_limit_refresh_state.has_pending_recovery()
                {
                    self.chat_widget.finish_rate_limit_recovery();
                }
            },
            AppEvent::OpenAnalytics { view: summary_view } => {
                tui.enter_alt_screen()?;
                let mut view = self.retained_analytics.take().unwrap_or_else(|| {
                    Box::new(crate::analytics::AnalyticsView::new(self.keymap.list.clone()))
                });
                view.keymap = self.keymap.list.clone();
                if summary_view.is_some() {
                    view.select_summary(summary_view);
                }
                view.open(
                    app_server.request_handle(),
                    tui.frame_requester(),
                    self.model_catalog.try_list_models()?,
                    std::sync::Arc::new(self.config.clone()),
                );
                self.overlay = Some(Overlay::Analytics(view));
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenRateLimitResetCredits => {
                let request_id = self.chat_widget.show_rate_limit_reset_loading_popup();
                self.refresh_rate_limits(
                    app_server,
                    RateLimitRefreshOrigin::ResetPicker { request_id },
                );
            }
            AppEvent::OpenRateLimitResetConfirmation {
                picker_request_id,
                confirmation_gate,
                credit_id,
                reset_title,
                reset_detail,
                reset_description,
            } => {
                self.chat_widget.show_rate_limit_reset_confirmation(
                    picker_request_id,
                    confirmation_gate,
                    credit_id,
                    reset_title,
                    reset_detail,
                    reset_description,
                );
            }
            AppEvent::ConsumeRateLimitResetCredit {
                idempotency_key,
                credit_id,
            } => {
                if let Some(request_id) = self
                    .chat_widget
                    .start_rate_limit_reset_consumption(&idempotency_key)
                {
                    self.consume_rate_limit_reset_credit(
                        app_server,
                        request_id,
                        idempotency_key,
                        credit_id,
                    );
                }
            }
            AppEvent::RateLimitResetCreditConsumed {
                request_id,
                idempotency_key,
                credit_id,
                result,
            } => {
                if let Err(err) = &result {
                    tracing::warn!(
                        "account/rateLimitResetCredit/consume failed during TUI request: {err}"
                    );
                }
                if self.chat_widget.finish_rate_limit_reset_consume(
                    request_id,
                    idempotency_key,
                    credit_id,
                    result,
                ) {
                    // Reads started before redemption must not restore the pre-reset banner.
                    self.rate_limit_hard_stop_generation =
                        self.rate_limit_hard_stop_generation.wrapping_add(1);
                    self.rate_limit_refresh_state.invalidate_recovery();
                    self.chat_widget.clear_backend_banner();
                    self.refresh_rate_limits(
                        app_server,
                        RateLimitRefreshOrigin::ResetConsume { request_id },
                    );
                }
            }
            AppEvent::ThreadUsageLoaded {
                thread_id,
                request_id,
                result,
            } => {
                self.chat_widget.finish_thread_usage_refresh(thread_id, request_id, result);
            }
            AppEvent::AgentsOverviewUsageLoaded { thread_id, request_id, result } => {
                self.finish_agents_overview_usage(thread_id, request_id, result);
            }
            AppEvent::CommitPendingUsageOutput => {
                self.insert_pending_usage_output_if_ready(tui);
            }
            AppEvent::CommitPendingUsageOutputAfterStreamShutdown => {
                self.insert_pending_usage_output_after_stream_shutdown(tui);
            }
            AppEvent::ConnectorsLoaded {
                thread_id,
                cwd,
                generation,
                result,
                is_final,
            } => {
                if thread_id == self.current_displayed_thread_id()
                    && cwd.as_path() == self.chat_widget.config_ref().cwd.as_path()
                    && generation == self.chat_widget.connector_scope_generation()
                {
                    self.chat_widget.on_connectors_loaded(result, is_final);
                }
            }
            AppEvent::InstalledConnectorMentionsLoaded {
                thread_id,
                cwd,
                generation,
                result,
            } => {
                if thread_id == self.current_displayed_thread_id()
                    && cwd.as_path() == self.chat_widget.config_ref().cwd.as_path()
                    && generation == self.chat_widget.connector_scope_generation()
                {
                    self.chat_widget
                        .on_connector_mentions_loaded(generation, result);
                }
            }
            AppEvent::UpdateReasoningEffort(effort) => {
                self.on_update_reasoning_effort(effort.clone());
                self.sync_active_thread_reasoning_setting(app_server, effort)
                    .await;
            }
            AppEvent::UpdateLunaReserveReasoning { thread_id, effort } => {
                self.update_luna_reserve_reasoning(app_server, thread_id, effort)
                    .await;
            }
            AppEvent::UpdateModel(model) => {
                if self
                    .active_thread_model_setting_update_params(model.clone())
                    .is_some_and(|params| params.permissions.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                let model_changed = self.chat_widget.current_model() != model
                    || self.chat_widget.current_collaboration_mode().model() != model;
                if model_changed {
                    self.chat_widget.set_model(&model);
                    self.sync_active_thread_model_setting(app_server, model, /*effort*/ None)
                        .await;
                    self.sync_active_thread_service_tier_to_cached_session()
                        .await;
                }
            }
            AppEvent::ApplyModelSelection { model, effort } => {
                if app_server.thread_params_mode().settings_owner()
                    == ThreadSettingsOwner::Server
                {
                    self.select_session_model(
                        app_server,
                        model,
                        effort,
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                } else {
                    self.apply_default_model_selection(app_server, model, effort)
                        .await;
                }
            }
            AppEvent::ScopedModelPicker { .. } | AppEvent::AstraSelectedFromModelPicker { .. } => unreachable!("picker event unwrapped"),
            AppEvent::BackgroundVoiceError { thread_id, message } => {
                if self.chat_widget.thread_id() == Some(thread_id) {
                    self.chat_widget.add_error_message(message);
                } else {
                    self.threads.background_voice_error = Some((thread_id, message));
                }
            }
            AppEvent::RealtimeConversationStateChanged => {
                self.repaint_agents_overview();
            }
            AppEvent::ResetRemovedVoice(key, thread_id, ready) => {
                if let Some(job) = self.threads.overview.pending_archives.get_mut(&key).filter(|j| !j.restored.contains(&thread_id)) {
                    job.targets.insert(thread_id);
                    let owned = self.voice_owner_thread_id() == Some(thread_id);
                    let _ = ready.send(owned && self.take_voice_stop().is_some());
                }
            }
            AppEvent::VoiceControl { thread_id, control } => {
                if thread_id == self.chat_widget.thread_id() || self.voice_owner_thread_id().is_some() {
                    crate::boxed_future!(self.control_voice(control)).await;
                }
            }
            AppEvent::RealtimeSleepStopTimeout { thread_id, attempt_id } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id) {
                    owner.on_realtime_sleep_stop_timeout(attempt_id);
                }
            }
            AppEvent::RealtimeSessionLockStopped { thread_id } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id) {
                    owner.stop_if_session_locked();
                }
            }
            AppEvent::RealtimeWebrtcOfferCreated {
                thread_id,
                attempt_id,
                result,
            } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id) {
                    owner.on_realtime_webrtc_offer_created(thread_id, attempt_id, result);
                } else if let Ok(offer) = result {
                    offer.handle.close();
                }
            }
            AppEvent::RealtimeCallCreated { thread_id, attempt_id, result } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id)
                    && owner.is_starting_realtime_attempt(thread_id, attempt_id)
                {
                    let result = match result {
                        Ok(call)
                            if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud =>
                        {
                            // ICE must start before Cloud can join the existing media call.
                            owner.accept_realtime_call(
                                call.answer_sdp,
                            );
                            let registration = owner.begin_cloud_realtime_attachment();
                            let mut server = app_server.request_view();
                            self.dispatch_cloud_voice_request(async move {
                                let start = server.thread_realtime_start(
                                    thread_id, call.call_id, call.voice_session_id,
                                );
                                let result = futures::future::Abortable::new(start, registration)
                                    .await
                                    .ok()?;
                                Some(AppEvent::CloudRealtimeAttached { thread_id, attempt_id, result })
                            })
                            .await;
                            Ok(())
                        }
                        Ok(call) => {
                            owner.accept_realtime_call(
                                call.answer_sdp,
                            );
                            app_server
                                .thread_realtime_start(
                                    thread_id, call.call_id, call.voice_session_id,
                                )
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    self.threads.overview.voice_stop.take_if(|id| *id == thread_id);
                    self.handle_realtime_start_result(thread_id, result);
                }
            }
            AppEvent::CloudRealtimeAttached {
                thread_id,
                attempt_id,
                result,
            } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id)
                    && owner.finish_cloud_attachment(thread_id, attempt_id)
                {
                    self.handle_realtime_start_result(thread_id, result);
                }
            }
            AppEvent::CloudRealtimeStopFailed { thread_id, attempt_id, error } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id)
                    && owner.stopping_realtime_attempt(thread_id) == Some(attempt_id)
                {
                    owner.record_realtime_failure(crate::chatwidget::RealtimeFailureCause::AppServerRequest);
                    if !self.recover_voice_transport_error(thread_id, &error)
                        && let Some(owner) = self.voice_widget_for_thread(thread_id)
                    {
                        owner.reset_realtime_conversation();
                        owner.add_realtime_error(format!("Voice conversation failed: {error:#}"));
                    }
                }
            }
            AppEvent::RealtimeWebrtcConnected {
                thread_id,
                attempt_id,
                result,
            } => {
                if let Some(owner) = self.voice_widget_for_thread(thread_id) {
                    owner.on_realtime_webrtc_connected(attempt_id, result);
                }
            }
            AppEvent::StopRealtimeConversation { thread_id } => {
                match tokio::time::timeout(
                    SHUTDOWN_FIRST_EXIT_TIMEOUT,
                    app_server.thread_realtime_stop(thread_id),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(
                        %thread_id,
                        %error,
                        "failed to stop voice conversation after switching threads"
                    ),
                    Err(_) => tracing::warn!(
                        %thread_id,
                        "timed out stopping voice conversation after switching threads"
                    ),
                }
            }
            AppEvent::SettingsSelectionClosed => {
                #[cfg(any(target_os = "windows", test))]
                let windows_sandbox_setup_pending =
                    self.windows_sandbox.pending_setup.is_some();
                #[cfg(not(any(target_os = "windows", test)))]
                let windows_sandbox_setup_pending = false;
                if self.chat_widget.no_modal_or_popup_active()
                    && !windows_sandbox_setup_pending
                {
                    self.chat_widget
                        .recover_inline_permission_profile_selection();
                }
                self.chat_widget.event_sender().send(AppEvent::SettingsSelectionSettled);
            }
            AppEvent::SettingsSelectionSettled => {
                if !self.chat_widget.permission_popup_pending
                    && self.chat_widget.no_modal_or_popup_active()
                    && !self
                        .chat_widget
                        .inline_permission_profile_selection_pending()
                    && !self
                        .chat_widget
                        .thread_id()
                        .is_some_and(|thread_id| {
                            self.threads.pending_server_profiles.contains_key(&thread_id)
                                || self
                                    .threads.overview.requested_permission_profiles
                                    .get(&thread_id)
                                    .is_some_and(|selection| {
                                        let config = self.chat_widget.config_ref();
                                        config
                                            .permissions
                                            .active_permission_profile()
                                            .is_none_or(|active| {
                                                active.id != selection.profile_id
                                            })
                                            || selection.approval_policy.is_some_and(|policy| {
                                                config.permissions.approval_policy.value()
                                                    != policy.to_core()
                                            })
                                            || selection
                                                .approvals_reviewer
                                                .is_some_and(|reviewer| {
                                                    config.approvals_reviewer != reviewer
                                                })
                                    })
                        })
                {
                    let config = self.chat_widget.config_ref();
                    let permissions_override = Self::turn_permissions_override_from_config(
                        config,
                        config.permissions.active_permission_profile().as_ref(),
                        self.runtime_permission_profile_override
                            .as_ref()
                            .and_then(RuntimePermissionProfileOverride::turn_permission_profile),
                    );
                    if turn_permissions_overrides(permissions_override, config.cwd.as_path())
                        .is_ok()
                    {
                        self.chat_widget
                            .set_queue_autosend_suppressed(/*suppressed*/ false);
                        self.chat_widget.maybe_send_next_queued_input();
                    }
                }
            }
            AppEvent::FetchPermissionProfiles { request_id, thread_cwd } => {
                if self.chat_widget.permission_popup_request_is_current(request_id) {
                    crate::permission_discovery::fetch(
                        app_server,
                        request_id,
                        self.chat_widget.config_ref(),
                        thread_cwd.as_deref(),
                        self.chat_widget.event_sender().clone(),
                    );
                }
            }
            AppEvent::PermissionProfilesLoaded { request_id, result } => {
                self.chat_widget.on_permission_profiles_loaded(request_id, result);
            }
            AppEvent::SyncModelCatalog => {
                self.model_catalog = self.chat_widget.model_catalog();
            }
            AppEvent::FetchModels { request_id } => {
                if self.chat_widget.model_popup_request_is_current(request_id) {
                    self.model_catalog = self.chat_widget.model_catalog();
                    // Only a refresh blocking turn submission needs a bounded wait.
                    let timeout = self.chat_widget.daybreak_refresh_pending.then_some(Duration::from_secs(/*secs*/ 5));
                    app_server.fetch_models(request_id, &self.model_catalog, timeout, self.chat_widget.event_sender().clone());
                }
            }
            AppEvent::ModelsLoaded { request_id, result: Ok(models) }
                if self.chat_widget.model_popup_request_is_current(request_id)
                    && self.chat_widget.daybreak_uses_api_key_auth() =>
            {
                let checked = app_server.constrain_api_key_models(
                    self.chat_widget.config_ref(),
                    self.chat_widget.thread_id(),
                    /*requirements*/ None,
                    models,
                );
                let tx = self.chat_widget.event_sender().clone();
                tokio::spawn(async move {
                    tx.send(AppEvent::ApiKeyCompatModelsLoaded { request_id, result: Ok(checked.await) });
                });
            }
            AppEvent::ModelsLoaded { request_id, result }
            | AppEvent::ApiKeyCompatModelsLoaded { request_id, result } => {
                let result = match app_server.request_handle() {
                    AppServerRequestHandle::Cloud(handle) if !handle.model_catalog_is_current() => {
                        Err("Cloud model catalog account changed.".into())
                    }
                    _ => result,
                };
                self.chat_widget.on_models_loaded(request_id, result);
                if !self.chat_widget.daybreak_refresh_pending
                    && let Some((fork_id, prompt)) = self.chat_widget.pending_safety_rewrite.take()
                    && self.active_thread_id() == Some(fork_id)
                {
                    super::safety_recourse::submit_rewrite(self, app_server, fork_id, prompt).await;
                }
                let catalog = self.chat_widget.model_catalog();
                if !Arc::ptr_eq(&self.model_catalog, &catalog) {
                    self.model_catalog = catalog;
                    if self.model_catalog.is_default_provider() {
                        app_server.set_available_models(self.model_catalog.try_list_models()?);
                    }
                    self.sync_active_thread_service_tier_to_cached_session().await;
                }
            }
            AppEvent::OpenReasoningPopup { model } => {
                self.chat_widget.open_reasoning_popup(model);
            }
            AppEvent::OpenAdvancedReasoningPopup { model } => {
                self.chat_widget.open_advanced_reasoning_popup(model);
            }
            AppEvent::ApplyAdvancedReasoning { model, effort } => {
                self.request_follow_transcript();
                if app_server.thread_params_mode().settings_owner()
                    == ThreadSettingsOwner::Server
                {
                    self.select_session_model(
                        app_server,
                        model,
                        Some(effort),
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                    if let Some(model) = sparkle_model.as_ref() {
                        self.chat_widget
                            .on_sparkle_model_selected_from_picker(model);
                    }
                    return Ok(AppRunControl::Continue);
                }
                if self
                    .active_thread_model_setting_update_params(model.clone())
                    .is_some_and(|params| params.permissions.is_some())
                    && self.reject_pending_permission_change()
                {
                    return Ok(AppRunControl::Continue);
                }
                let model_changed = self.chat_widget.current_model() != model
                    || self.chat_widget.current_collaboration_mode().model() != model;
                let default_effort =
                    self.on_apply_advanced_reasoning(model.as_str(), effort.clone());
                if model_changed {
                    self.sync_active_thread_model_setting(
                        app_server,
                        model.clone(),
                        Some(effort.clone()),
                    )
                    .await;
                } else if let Some(mut params) =
                    self.active_thread_reasoning_setting_update_params(Some(effort.clone()))
                {
                    params.collaboration_mode =
                        Some(self.chat_widget.effective_collaboration_mode());
                    self.send_thread_settings_update(app_server, params).await;
                }
                self.sync_active_thread_service_tier_to_cached_session()
                    .await;

                if let Some(default_effort) = default_effort.as_ref()
                    && let Err(err) = self.persist_model_defaults(
                        app_server.request_handle(),
                        crate::config_update::build_model_selection_edits(
                            model.as_str(),
                            Some(default_effort),
                        ),
                        "default model and reasoning effort",
                    )
                    .await
                {
                    let error = format_config_error(&err);
                    tracing::error!(error = %error, "failed to persist conversation model");
                    self.chat_widget
                        .add_error_message(format!("Failed to save default model: {error}"));
                } else {
                    self.chat_widget.add_info_message(
                        format!("Model changed to {model} {effort} for this conversation"),
                        /*hint*/ None,
                    );
                }
            }
            AppEvent::OpenPlanReasoningScopePrompt { model, effort } => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
                    self.select_session_model(
                        app_server,
                        model,
                        effort,
                        /*service_tier*/ None,
                        ModelSelectionScope::CloudDefault,
                    )
                    .await;
                } else {
                    self.chat_widget
                        .open_plan_reasoning_scope_prompt(model, effort);
                }
            }
            AppEvent::OpenAllModelsPopup => {
                self.chat_widget.open_all_models_popup();
            }
            AppEvent::OpenFullAccessConfirmation {
                preset,
                return_to_permissions,
                profile_selection,
            } => {
                self.chat_widget.open_full_access_confirmation(
                    preset,
                    return_to_permissions,
                    profile_selection,
                );
            }
            AppEvent::ApplyPermissionShortcut { thread_id, selection } => {
                self.apply_permission_shortcut(app_server, thread_id, selection).await;
            }
            AppEvent::OpenFeedback => {
                let share = self.feedback_share_target(app_server).await;
                self.chat_widget.open_feedback(app_server.thread_params_mode(), share);
            }
            AppEvent::OpenFeedbackNote {
                category,
                consent,
                share,
            } => {
                self.thread_views.current_mut().chat_widget.open_feedback_note(
                    category,
                    consent,
                    share,
                    self.feedback_audience,
                    !app_server.uses_remote_workspace(),
                );
            }
            AppEvent::OpenFeedbackConsent { category, share } => {
                self.chat_widget.open_feedback_consent(share, category, app_server.thread_params_mode());
            }
            AppEvent::SubmitFeedback {
                category,
                reason,
                turn_id,
                consent,
                destination,
            } => {
                self.submit_feedback(app_server, category, reason, turn_id, consent, destination);
            }
            AppEvent::CloudFeedbackReady(key, cell) => {
                self.threads.pending_feedback.entry(key).or_default().push(cell);
            }
            AppEvent::FeedbackSubmitted {
                origin_thread_id,
                category,
                include_logs,
                result,
            } => {
                self.handle_feedback_submitted(origin_thread_id, category, include_logs, result)
                    .await;
            }
            AppEvent::LaunchExternalEditor => {
                if self.chat_widget.external_editor_state() == ExternalEditorState::Active {
                    self.launch_external_editor(tui).await;
                }
            }
            AppEvent::RefreshWindowsSandbox { thread_id } => {
                #[cfg(any(target_os = "windows", test))]
                self.refresh_windows_sandbox_for_thread(app_server, thread_id).await;
                #[cfg(not(any(target_os = "windows", test)))]
                let _ = thread_id;
            }
            AppEvent::OpenWindowsSandboxEnablePrompt {
                preset,
                profile_selection,
            } => {
                self.chat_widget
                    .open_windows_sandbox_enable_prompt(preset, profile_selection);
            }
            AppEvent::OpenWindowsSandboxFallbackPrompt {
                preset,
                profile_selection,
            } => {
                #[cfg(any(target_os = "windows", test))]
                {
                    self.windows_sandbox.pending_setup = None;
                }
                self.session_telemetry.counter(
                    "codex.windows_sandbox.fallback_prompt_shown",
                    /*inc*/ 1,
                    &[],
                );
                self.chat_widget.clear_windows_sandbox_setup_status();
                if let Some(started_at) = self.windows_sandbox.setup_started_at.take() {
                    self.session_telemetry.record_duration(
                        "codex.windows_sandbox.elevated_setup_duration_ms",
                        started_at.elapsed(),
                        &[("result", "failure")],
                    );
                }
                self.chat_widget
                    .open_windows_sandbox_fallback_prompt(preset, profile_selection);
            }
            AppEvent::BeginWindowsSandboxElevatedSetup {
                preset,
                profile_selection,
            } => {
                #[cfg(target_os = "windows")]
                self.begin_windows_sandbox_setup(
                    app_server,
                    preset,
                    profile_selection,
                    WindowsSandboxEnableMode::Elevated,
                )
                .await;
                #[cfg(not(target_os = "windows"))]
                let _ = (preset, profile_selection);
            }
            AppEvent::BeginWindowsSandboxLegacySetup {
                preset,
                profile_selection,
            } => {
                #[cfg(target_os = "windows")]
                self.begin_windows_sandbox_setup(
                    app_server,
                    preset,
                    profile_selection,
                    WindowsSandboxEnableMode::Legacy,
                )
                .await;
                #[cfg(not(target_os = "windows"))]
                let _ = (preset, profile_selection);
            }
            AppEvent::EnableWindowsSandboxForAgentMode {
                preset,
                mode,
                profile_selection,
            } => {
                #[cfg(any(target_os = "windows", test))]
                {
                    self.windows_sandbox.pending_setup = None;
                }
                #[cfg(target_os = "windows")]
                {
                    self.chat_widget.clear_windows_sandbox_setup_status();
                    if let Some(started_at) = self.windows_sandbox.setup_started_at.take()
                        && mode == WindowsSandboxEnableMode::Elevated
                    {
                        self.session_telemetry.record_duration(
                            "codex.windows_sandbox.elevated_setup_duration_ms",
                            started_at.elapsed(),
                            &[("result", "success")],
                        );
                    }
                    let selected_mode = match mode {
                        WindowsSandboxEnableMode::Elevated => WindowsSandboxSetupMode::Elevated,
                        WindowsSandboxEnableMode::Legacy => WindowsSandboxSetupMode::Unelevated,
                    };
                    let elevated_enabled = selected_mode == WindowsSandboxSetupMode::Elevated;
                    if self
                        .verify_windows_sandbox_mode_after_setup(app_server, selected_mode)
                        .await
                    {
                            self.chat_widget.windows_sandbox_elevated_setup_complete =
                                elevated_enabled;
                            if let Some(selection) = profile_selection {
                                let inline = self.chat_widget.complete_inline_permission_profile_selection();
                                self.select_permission_profile(app_server, selection).await;
                                if inline {
                                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                                }
                            } else {
                                self.chat_widget.event_sender().send(AppEvent::CodexOp(
                                    AppCommand::override_turn_context(
                                        /*cwd*/ None,
                                        Some(AskForApproval::from(preset.approval)),
                                        Some(self.config.approvals_reviewer),
                                        Some(preset.permission_profile.clone()),
                                        Some(preset.active_permission_profile.clone()),
                                        /*model*/ None,
                                        /*effort*/ None,
                                        /*summary*/ None,
                                        /*service_tier*/ None,
                                        /*collaboration_mode*/ None,
                                    ),
                                ));
                                self.chat_widget.event_sender().send(AppEvent::UpdateAskForApprovalPolicy(
                                    AskForApproval::from(preset.approval),
                                ));
                                self.chat_widget.event_sender()
                                    .send(AppEvent::UpdateActivePermissionProfile(
                                        preset.active_permission_profile.clone(),
                                    ));
                            }
                                self.chat_widget.add_plain_history_lines(vec![
                                    Line::from(vec!["• ".dim(), "Sandbox ready".into()]),
                                    Line::from(vec![
                                        "  ".into(),
                                        "Codex can now safely edit files and execute commands in your computer"
                                            .dark_gray(),
                                    ]),
                                ]);
                    } else if self
                        .chat_widget
                        .recover_inline_permission_profile_selection()
                    {
                        self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    } else {
                        self.chat_widget
                            .retain_input_after_failed_permission_selection();
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = (preset, mode, profile_selection);
                }
            }
            AppEvent::PersistModelSelection { model, effort } => {
                self.persist_default_model_selection(app_server.request_handle(), model, effort)
                    .await;
            }
            AppEvent::PersistDaybreakSelection { thread_id, enabled } => {
                Box::pin(self.persist_daybreak_selection(app_server, thread_id, enabled)).await;
            }
            AppEvent::SwitchToDaybreakModel { thread_id, model } => {
                Box::pin(self.switch_to_daybreak_model(app_server, thread_id, model)).await;
            }
            AppEvent::DisableUnavailableDaybreak { thread_id, model } => {
                if self.chat_widget.current_model() == model
                    && self.chat_widget.should_disable_daybreak(&model)
                    && Box::pin(self.set_thread_daybreak(app_server, thread_id, /*enabled*/ false)).await
                {
                    self.chat_widget.add_info_message(
                        format!("Daybreak has been turned off for new turns because it is not available for {model} with your current account and server. Prior cybersecurity context in this thread may cause a refusal. You can switch back to a model where you have Daybreak access and use /daybreak to re-enable it."),
                        /*hint*/ None,
                    );
                }
            }
            AppEvent::SelectSessionModel { model, effort, service_tier } => {
                self.request_follow_transcript();
                self.select_session_model(
                    app_server,
                    model,
                    effort,
                    service_tier,
                    ModelSelectionScope::Session,
                )
                .await;
            }
            AppEvent::OpenQuickDialEditor { target, dial } => {
                self.chat_widget.open_quick_dial_editor(target, dial);
            }
            AppEvent::OpenQuickDialSavePicker(dial) => {
                self.chat_widget.open_quick_dial_save_picker(dial);
            }
            AppEvent::ConfirmQuickDial { slot, dial } => self.chat_widget.confirm_quick_dial(slot, dial),
            AppEvent::SaveQuickDial { slot, dial } => {
                self.request_follow_transcript();
                self.save_quick_dial(slot, dial).await;
            }
            AppEvent::RecallQuickDial { slot, thread_id } => {
                if self.chat_widget.thread_id() == thread_id {
                    self.chat_widget.recall_quick_dial(slot);
                }
            }
            AppEvent::CyberModelAutoReviewNotice => {
                self.chat_widget.add_warning_message(
                    "Cyber models default to \"Approve for me\" for safety reasons.".to_string(),
                );
            }
            AppEvent::PluginUninstallLoaded {
                owner,
                cwd,
                plugin_id: _plugin_id,
                plugin_display_name,
                result,
            } => {
                let uninstall_succeeded = result.is_ok();
                if uninstall_succeeded {
                    self.refresh_parked_plugin_inventory(owner);
                    self.refresh_plugin_mentions_after_config_write();
                }
                self.chat_widget.on_plugin_uninstall_loaded(
                    cwd.clone(),
                    plugin_display_name,
                    result,
                );
                if uninstall_succeeded
                    && self.chat_widget.config_ref().cwd.as_path() == cwd.as_path()
                {
                    self.fetch_plugins_list(app_server, cwd);
                }
            }
            AppEvent::RefreshCloudSkillPicker => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
                    self.refresh_cloud_account_skills(app_server);
                }
            }
            AppEvent::RefreshCloudPluginPicker => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                    && self.config.features.enabled(Feature::Plugins)
                    && self.chat_widget.pending_plugin_mentions_refresh.is_none()
                {
                    self.refresh_plugin_mentions(app_server);
                }
            }
            AppEvent::RefreshPluginMentions => {
                self.refresh_plugin_mentions(app_server);
            }
            AppEvent::PluginMentionsLoaded { mut result, .. } => {
                self.chat_widget.pending_plugin_mentions_refresh = None;
                if !self.config.features.enabled(Feature::Plugins) {
                    result = Ok(None);
                }
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
                    self.chat_widget.on_cloud_plugin_mentions_loaded(result);
                } else {
                    self.chat_widget.on_plugin_mentions_loaded(result);
                }
            }
            AppEvent::OpenCloudPluginDetail { thread_id, plugin_id } => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                    && self.chat_widget.thread_id() == Some(thread_id)
                {
                    self.chat_widget.open_cloud_plugin_detail(&plugin_id);
                }
            }
            AppEvent::OpenCloudPluginsList { thread_id } => {
                if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                    && self.chat_widget.thread_id() == Some(thread_id)
                {
                    self.chat_widget.show_cached_cloud_plugins();
                }
            }
            AppEvent::OpenRealtimeSettings => {
                if crate::boxed_future!(self.ensure_voice_account()).await {
                    self.chat_widget.open_realtime_settings();
                }
            }
            AppEvent::OpenRealtimeSoundDevices => self.chat_widget.open_realtime_sound_devices(),
            AppEvent::OpenRealtimeVoices | AppEvent::PersistRealtimeVoiceSelection { .. }
                if self.voice_settings_pending =>
            {
                self.chat_widget.add_info_message(
                    "Voice settings request in progress.".to_owned(),
                    /*hint*/ None,
                );
            }
            AppEvent::OpenRealtimeVoices => self.load_realtime_voices(app_server),
            AppEvent::RealtimeVoicesLoaded { origin, result } => {
                self.voice_settings_pending = false;
                if origin == self.active_thread_id() {
                    match result {
                        Ok(settings) => {
                            self.chat_widget.open_realtime_voices(settings);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "failed to read voice settings");
                            self.chat_widget.add_error_message("Failed to read voice settings".to_owned());
                        }
                    }
                }
            }
            AppEvent::OpenRealtimeDevicePicker { kind } => self.list_realtime_devices(kind),
            AppEvent::OpenRealtimeInputChannels { device } => self.chat_widget.open_realtime_input_channels(device),
            AppEvent::RealtimeDevicesListed { origin, kind, result } => {
                if origin == self.active_thread_id() {
                    match result {
                        Ok(devices) => self.chat_widget.open_realtime_device_picker(kind, devices),
                        Err(error) => self.chat_widget.add_error_message(error),
                    }
                }
            }
            AppEvent::PersistRealtimeDevice { kind, name } => {
                self.persist_realtime_device(kind, name).await;
            }
            AppEvent::PersistRealtimeInputChannel { channel } => {
                self.persist_realtime_input_channel(channel).await;
            }
            AppEvent::PersistRealtimeVoiceSelection { voice } => {
                self.persist_realtime_voice(app_server, voice);
            }
            AppEvent::RealtimeVoiceSaved { origin, result } => {
                self.voice_settings_pending = false;
                if origin == self.active_thread_id() {
                    match result {
                        Ok(name) => self.chat_widget.add_info_message(
                            format!("Voice set to {name}."),
                            /*hint*/ None,
                        ),
                        Err(error) => {
                            tracing::warn!(%error, "failed to save voice");
                            self.chat_widget.add_error_message("Failed to save voice".to_owned());
                        }
                    }
                }
            }
            AppEvent::ToggleCloudServiceTier { thread_id, tier } => {
                if self.active_thread_id() == Some(thread_id)
                    && self.chat_widget.thread_id() == Some(thread_id)
                    && app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
                {
                    if !self.chat_widget.current_model_service_tier_commands().iter()
                        .any(|command| command.id == tier)
                    {
                        self.chat_widget.add_error_message(
                            "The selected Cloud model does not support that speed.".into(),
                        );
                        return Ok(AppRunControl::Continue);
                    }
                    let current = self.chat_widget.config_ref().service_tier.as_deref();
                    match app_server.toggle_cloud_service_tier(thread_id, current, tier) {
                        Some(tier) => {
                            let label = match tier.as_str() {
                                codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE => "standard",
                                "priority" => "fast",
                                tier => tier,
                            };
                            self.chat_widget.add_info_message(
                                format!("Selected {label} speed for the next new turn in this conversation"),
                                /*hint*/ None,
                            );
                        }
                        None => self.chat_widget.add_error_message(
                            "The Cloud account changed. Reopen the conversation before choosing a speed."
                                .into(),
                        ),
                    }
                }
            }
            AppEvent::PersistServiceTierSelection { service_tier } => {
                self.refresh_status_line();
                self.config.service_tier = service_tier.clone();
                self.sync_active_thread_service_tier_to_cached_session()
                    .await;
                let edits = crate::config_update::build_service_tier_selection_edits(
                    service_tier.as_deref(),
                );
                match self.persist_model_defaults(app_server.request_handle(), edits, "default service tier")
                    .await
                {
                    Ok(()) => {
                        let message = if let Some(service_tier) = service_tier {
                            format!("Service tier set to {service_tier}")
                        } else {
                            "Service tier cleared".to_string()
                        };
                        self.chat_widget.add_info_message(message, /*hint*/ None);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to persist service tier selection");
                        let error = format_config_error(&err);
                        self.chat_widget.add_error_message(format!(
                            "Failed to save default service tier: {error}\n\
                             You can continue this task. To save the default, resolve the error above, then switch to a different tier and back to the desired tier."
                        ));
                    }
                }
            }
            AppEvent::UpdateAskForApprovalPolicy(policy) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                let mut config = self.config.clone();
                if !self.try_set_approval_policy_on_config(
                    &mut config,
                    policy,
                    "Failed to set approval policy",
                    "failed to set approval policy on app config",
                ) {
                    return Ok(AppRunControl::Continue);
                }
                self.config = config;
                let approval_policy =
                    AskForApproval::from(self.config.permissions.approval_policy.value());
                self.runtime_approval_policy_override =
                    Some(RuntimeApprovalPolicyOverride::Explicit(approval_policy));
                self.chat_widget.set_approval_policy(approval_policy);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
            }
            AppEvent::UpdateActivePermissionProfile(active_permission_profile) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                let mut config = self.config.clone();
                let Some(permission_profile) = self
                    .try_set_builtin_active_permission_profile_on_config(
                        &mut config,
                        active_permission_profile.clone(),
                        "Failed to set permission profile",
                        "failed to set active permission profile on app config",
                    )
                else {
                    return Ok(AppRunControl::Continue);
                };
                let permission_profile_for_chat = permission_profile.clone();

                self.config = config;
                if let Err(err) = self
                    .chat_widget
                    .set_permission_profile_from_session_snapshot(
                        PermissionProfileSnapshot::active(
                            permission_profile_for_chat,
                            active_permission_profile.clone(),
                        ),
                    )
                {
                    tracing::warn!(%err, "failed to set permission profile on chat config");
                    self.chat_widget
                        .add_error_message(format!("Failed to set permission profile: {err}"));
                    return Ok(AppRunControl::Continue);
                }
                self.remember_selected_profile(&active_permission_profile);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
                self.chat_widget.submit_initial_user_message_if_pending();
            }
            AppEvent::SelectPermissionProfile(selection) => {
                let inline_selection = self
                    .chat_widget
                    .complete_inline_permission_profile_selection();
                self.select_permission_profile(app_server, selection).await;
                if inline_selection {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                }
            }
            AppEvent::UpdateApprovalsReviewer(policy) => {
                if self.reject_pending_permission_change() {
                    return Ok(AppRunControl::Continue);
                }
                self.runtime_approvals_reviewer_override = Some(policy);
                self.config.approvals_reviewer = policy;
                self.chat_widget.set_approvals_reviewer(policy);
                self.sync_active_thread_permission_settings_to_cached_session()
                    .await;
                if let Err(err) = crate::config_update::write_config_batch(
                    app_server.request_handle(),
                    vec![crate::config_update::replace_config_value(
                        "approvals_reviewer",
                        serde_json::json!(policy.to_string()),
                    )],
                )
                .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist approvals reviewer update"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save approvals reviewer: {}",
                        format_config_error(&err)
                    ));
                }
            }
            AppEvent::FetchExperimentalFeatures { thread_id, response_tx } => {
                self.fetch_experimental_features(app_server, thread_id, response_tx);
            }
            AppEvent::SaveExperimentalFeatures { thread_id, updates, response_tx } => {
                self.save_experimental_features(app_server, thread_id, updates, response_tx);
            }
            AppEvent::EnableFeatureForNewThreads(feature) => {
                self.enable_feature_for_new_threads(tui, app_server, feature)
                    .await;
            }
            AppEvent::UpdateFeatureFlags { updates } => {
                self.update_feature_flags(app_server, updates).await;
            }
            AppEvent::UpdateMemorySettings {
                use_memories,
                generate_memories,
            } => {
                self.update_memory_settings_with_app_server(
                    app_server,
                    use_memories,
                    generate_memories,
                )
                .await;
            }
            AppEvent::ResetMemories => {
                self.reset_memories_with_app_server(app_server).await;
            }
            AppEvent::UpdateRateLimitSwitchPromptHidden(hidden) => {
                self.chat_widget.set_rate_limit_switch_prompt_hidden(hidden);
            }
            AppEvent::UpdatePlanModeReasoningEffort(effort) => {
                self.on_update_plan_mode_reasoning_effort(effort);
                self.sync_active_thread_plan_mode_reasoning_setting(app_server)
                    .await;
            }
            AppEvent::PersistRateLimitSwitchPromptHidden => {
                self.local_settings.notices.hide_rate_limit_model_nudge = Some(true);
                if let Err(err) = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .set_hide_rate_limit_model_nudge(/*acknowledged*/ true)
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist rate limit switch prompt preference"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save rate limit reminder preference: {err}"
                    ));
                }
            }
            AppEvent::PersistPlanModeReasoningEffort(effort) => {
                self.request_follow_transcript();
                let key_path = "plan_mode_reasoning_effort";
                let edit = if let Some(effort) = effort {
                    crate::config_update::replace_config_value(
                        key_path,
                        serde_json::json!(effort.to_string()),
                    )
                } else {
                    crate::config_update::clear_config_value(key_path)
                };
                if let Err(err) = self.persist_model_defaults(
                    app_server.request_handle(),
                    vec![edit],
                    "Plan mode reasoning effort",
                )
                .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist plan mode reasoning effort"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save Plan mode reasoning effort: {err}"
                    ));
                }
            }
            AppEvent::PersistModelMigrationPromptAcknowledged {
                from_model,
                to_model,
            } => {
                if let Err(err) = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .record_model_migration_seen(from_model.as_str(), to_model.as_str())
                    .apply()
                    .await
                {
                    tracing::error!(
                        error = %err,
                        "failed to persist model migration prompt acknowledgement"
                    );
                    self.chat_widget.add_error_message(format!(
                        "Failed to save model migration prompt preference: {err}"
                    ));
                }
            }
            AppEvent::Dot(_) => unreachable!("Dot events have a separate dispatch path"),
            AppEvent::OpenAgentsOverview => self.open_agents_overview(app_server),
            AppEvent::GuardAgentsTaskKey(key) => {
                self.chat_widget.set_view_transition_key_guard(
                    crate::activation_key_guard::ActivationKeyGuard::for_task_action(key, std::time::Instant::now()),
                );
            }
            AppEvent::OpenAgentsOverviewFromKey(key) => {
                self.open_agents_overview_from_key(app_server, key);
            }
            AppEvent::SearchAgentsOverview(id, limit) => {
                self.search_agents_overview(tui.frame_requester(), app_server, id, limit);
            }
            AppEvent::AgentsOverviewSearchPage { id, backend_id, rows, cursor, ok } => {
                self.apply_agents_overview_search_page(id, backend_id, rows, cursor, ok);
            }
            AppEvent::ShowMoreAgentsOverview => self.show_more_agents_overview(app_server),
            AppEvent::RefreshViewedThread { backend_id, thread_id, revision } => {
                if app_server.backend_id() == backend_id {
                    app_server.frozen_receipt.take_if(|(id, rev)| *id == thread_id && *rev == revision);
                    self.threads.overview.refresh_thread_ids.insert(thread_id);
                    self.refresh_changed_agents_overview_threads(app_server);
                }
            }
            AppEvent::NewAgentsOverviewSession { cwd, .. } => {
                return Box::pin(self.new_agents_overview_session(tui, app_server, cwd)).await;
            }
            AppEvent::AgentsOverviewGroupsUpdated => self.repaint_agents_overview(),
            AppEvent::AgentsOverviewThreadsLoaded { request_id, result } => {
                self.apply_agents_overview_thread_refresh(app_server, request_id, result);
            }
            AppEvent::OpenThreadLink { thread_id } => {
                return Box::pin(thread_links::open_thread_link(self, tui, app_server, thread_id)).await;
            }
            AppEvent::SelectAgentsOverviewThread { thread_id }
                if self.threads.overview.blocks_open(&thread_id) => {}
            AppEvent::SelectAgentsOverviewThread { thread_id } => {
                let selection = self.docked_selection(thread_id);
                let result = crate::boxed_future!(self.select_agents_overview_thread(tui, app_server, thread_id)).await;
                match result? {
                    AppRunControl::Continue
                        if self.task_root.is_none()
                            && self.overview_selected_index().is_none() => {
                        self.open_agents_overview(app_server);
                    }
                    AppRunControl::Continue => {
                        self.finish_docked_selection(tui, app_server, selection).await;
                    }
                    AppRunControl::Exit(reason) => return Ok(AppRunControl::Exit(reason)),
                }
            }
            AppEvent::BackfillResumedSubagents { thread_id, backend_id } => {
                if self.task_root == Some(backend_id.thread(thread_id)) && app_server.backend_id() == backend_id {
                    // Earlier replay events have populated the destination's transcript.
                    self.refresh_owned_transcript(tui)?;
                    if !crate::boxed_future!(self.backfill_loaded_subagent_threads(app_server)).await.completed {
                        crate::boxed_future!(self.backfill_loaded_subagent_threads(app_server)).await;
                    }
                    // The scan may outlast the press-only guard window.
                    if self.startup_protected_input_boundary && self.chat_widget.has_active_modal() {
                        self.discard_startup_modal_input(tui)?;
                    }
                    if !self.chat_widget.is_read_only_view() {
                        // Backfill makes parked child requests eligible for replay.
                        // The event loop paints and protects any newly opened modal.
                        crate::boxed_future!(self.replay_agents_overview_requests(app_server, thread_id)).await;
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::ForkAgentsOverviewThread { thread_id } => {
                if self.reconnect.offline {
                    return Ok(AppRunControl::Continue);
                }
                if !self.threads.side_threads.is_empty()
                    && self.current_displayed_thread_id() != Some(thread_id)
                {
                    self.add_agents_overview_error(
                        "Close the side conversation before forking another task.".into(),
                    );
                    return Ok(AppRunControl::Continue);
                }
                // Attachment replay must not submit queued input on the source task.
                self.chat_widget.fork_in_progress = true;
                let control = crate::boxed_future!(self.select_agents_overview_thread(tui, app_server, thread_id)).await;
                if matches!(&control, Ok(AppRunControl::Continue))
                    && self.current_displayed_thread_id() == Some(thread_id)
                {
                    if let Some(input) = self.chat_widget.capture_thread_input_state() {
                        self.threads.input_states.insert(self.thread_view_key(thread_id), input);
                    }
                    self.app_event_tx.send(AppEvent::ForkAgentsOverviewThreadReady { thread_id });
                } else {
                    self.chat_widget.fork_in_progress = false;
                }
                return control;
            }
            AppEvent::ForkAgentsOverviewThreadReady { .. } => unreachable!("normalized above"),
            AppEvent::NewAgentsOverviewWorktree { cwd, .. } => {
                Box::pin(self.new_agents_overview_worktree(tui, app_server, cwd)).await;
            }
            AppEvent::AgentsOverviewWorktreeCreated(result) => {
                self.pending_managed_worktree_creation = false;
                self.agents_overview.view_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).creating_worktree = false;
                match result {
                    Ok(mut pending) => {
                        let Some(checkout) = pending.checkout.take() else {
                            return Ok(AppRunControl::Continue);
                        };
                        let manager = pending.manager.clone();
                        let cwd = AbsolutePathBuf::try_from(checkout.cwd.clone())?;
                        return Box::pin(self.start_agents_overview_session(tui, app_server, Some(cwd.into()), Some((manager, checkout)), /*startup_draft*/ None)).await;
                    }
                    Err(error) => self.add_agents_overview_error(error),
                }
            }
            AppEvent::RenameAgentsOverviewThread { thread_id, name } => {
                let selection = self.overview_selected_thread_id();
                self.rename_thread(app_server, thread_id, name, RenameOrigin::Overview { selection });
            }
            AppEvent::ThreadNameSaved { key, saved } => {
                self.finish_thread_rename(app_server, key, saved).await;
            }
            AppEvent::ToggleAgentsOverviewPin { thread_id, pinned, target } => {
                self.toggle_agents_overview_pin(thread_id, pinned, target, async |cloud| {
                    cloud.preview_login_is_current().await
                });
            }
            AppEvent::AgentsOverviewPinToggled {
                backend_id,
                request_id,
                thread_id,
                pinned,
                result,
            } => {
                self.complete_agents_overview_pin(
                    app_server, backend_id, request_id, thread_id, pinned, result,
                );
            }
            AppEvent::SuggestThreadName {
                thread_id,
                request_id,
            } => {
                self.suggest_thread_name(app_server, thread_id, request_id)
                    .await;
            }
            AppEvent::ThreadTitleStarted {
                backend_id: _,
                origin,
                cancellation,
                thread_id,
                destination,
                prompt,
                expected_name,
                fallback_title,
                effort,
                result,
            } => {
                self.on_thread_title_started(
                    app_server,
                    origin.0,
                    thread_id,
                    destination,
                    prompt,
                    expected_name,
                    fallback_title,
                    effort,
                    result,
                    cancellation,
                );
            }
            AppEvent::GeneratedThreadTitle {
                backend_id: _,
                cancellation,
                thread_id,
                temporary_thread_id,
                destination,
                result,
            } => {
                if let Some(temporary_thread_id) = temporary_thread_id {
                    self.threads.temporary_structured_requests.remove(&temporary_thread_id);
                }

                if cancellation.is_cancelled() {
                    return Ok(AppRunControl::Continue);
                }
                self.finish_thread_title_generation(thread_id, destination);
                if let ThreadTitleDestination::RenameSuggestion { request_id } = destination {
                    let suggestion = result.ok()
                        .and_then(|response| super::thread_title::parse_thread_title(&response));
                    self.chat_widget.apply_thread_name_suggestion(
                        thread_id, request_id, suggestion.as_deref(),
                    );
                }
            }
            AppEvent::HideAgentsOverviewThread { thread_id } => {
                self.prepare_agents_overview_removal(&HashSet::from([thread_id]));
                self.threads.overview.hidden_threads.insert(thread_id);
                self.repaint_agents_overview();
            }
            AppEvent::ConfirmAgentsOverviewAction { thread_id, action } => {
                self.confirm_agents_overview_action(thread_id, action);
            }
            AppEvent::RunAgentsOverviewAction { thread_id, action } => {
                self.run_agents_overview_action(tui, app_server, thread_id, action).await?;
            }
            AppEvent::StopAgentsOverviewThread { thread_id } => {
                self.stop_agents_overview_thread(app_server, thread_id)
                    .await;
            }
            AppEvent::OpenAgentPicker => {
                self.open_agent_picker(app_server).await;
            }
            AppEvent::ReplayAgentApprovals(root) => {
                if app_server.backend_id() == root.backend_id && self.task_root == Some(root) {
                    self.replay_agents_overview_requests(app_server, root.thread_id).await;
                }
            }
            AppEvent::DiscoverSidebarAgents(root) => {
                if self.task_root == Some(root) && app_server.backend_id() == root.backend_id && !self.reconnect.offline {
                    self.refresh_agent_picker_threads(app_server, root.thread_id);
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::AgentPickerThreadsLoaded {
                root,
                request_id,
                result,
            } => {
                if self.task_root == Some(root)
                    && app_server.backend_id() == root.backend_id
                    && let Some(link) = self.apply_agent_picker_thread_refresh(
                        app_server,
                        root.thread_id,
                        request_id,
                        result,
                    )
                    && self.sidebar_agent_link_root(tui, link.source) == Some(root.thread_id)
                {
                    Box::pin(self.follow_sidebar_link(tui, app_server, sidebar_visibility::Link::Agent(link.agent))).await?;
                }
            }
            AppEvent::SelectAgentThread(thread_id) => {
                self.select_agent_thread(tui, app_server, thread_id)
                    .await?;
            }
            AppEvent::StartSide {
                parent_thread_id,
                user_message,
                mode,
            } => {
                return crate::boxed_future!(self.handle_start_side(tui, app_server, parent_thread_id, user_message, mode)).await;
            }
            AppEvent::SideCreated {
                backend_id: _,
                parent,
                request,
                result,
            } => {
                Box::pin(self.finish_side_creation(tui, app_server, parent, request, result)).await;
            }
            AppEvent::SideChatRemovalFinished { backend_id, target, request, action, result } => {
                if backend_id == app_server.backend_id()
                    && let Some(side) = self.threads.side_threads.get_mut(&target)
                    && side.close_request == Some(request)
                {
                    side.close_request = None;
                    match (action, result) {
                        (sidebar_close::Action::Archive, Ok(())) => {
                            self.invalidate_saved_chat_discovery(
                                app_server, target, /*removed*/ true, /*displayed*/ true,
                            );
                            sidebar_close::forget_archived(self, tui, app_server, target).await?;
                        }
                        (sidebar_close::Action::CloseTab, Ok(())) => {
                            self.threads.abandoned_side_threads.insert(target);
                            self.discard_thread_local_state(target).await;
                        }
                        (_, Err(message)) => {
                            if action == sidebar_close::Action::Archive {
                                // The server may have stopped the writer before the file move failed.
                                if let Some(channel) = self.threads.thread_event_channels.get_mut(&target) {
                                    channel.mark_replay_only();
                                }
                                self.mark_agent_picker_thread_closed(target);
                            }
                            self.add_agents_overview_error(message);
                        }
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::SideChatArchived { backend_id, target } => {
                if backend_id == app_server.backend_id() {
                    sidebar_close::forget_archived(self, tui, app_server, target).await?;
                }
            }
            AppEvent::SavedChatPrepared { target, request, result } => {
                Box::pin(self.finish_saved_chat(tui, app_server, target, request, *result)).await?;
            }
            AppEvent::SavedChatReleased { target, request } => {
                self.finish_saved_release(target, request);
            }
            AppEvent::StartQueuedSavedChat => {
                if let Some(target) = self.waiting_saved_chat()
                    && target.backend_id == app_server.backend_id()
                {
                    let wanted = self.wants_saved_chat(target);
                    self.sidebar_mut().opening = None;
                    if wanted {
                        Box::pin(self.open_saved_chat(tui, app_server, target)).await?;
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::OpenSidebarAgent { backend, source, agent } => {
                if backend == app_server.backend_id()
                    && let Some(root) = self.sidebar_agent_link_root(tui, source)
                {
                    if self.is_confirmed_sidebar_agent(root, agent) {
                        Box::pin(self.follow_sidebar_link(tui, app_server, sidebar_visibility::Link::Agent(agent))).await?;
                    } else if self.agents().picker_refresh.as_ref().is_some_and(|refresh| refresh.root == root) {
                        // Resume can paint a link before its owning thread list returns.
                        self.sidebar_mut().agents.pending_link = Some(sidebar_subagents::PendingLink { backend, source, agent });
                    }
                }
            }
            AppEvent::OpenSidebarDocument { fallback_for, backend_id, source, focused_thread, link } => {
                if app_server.backend_id() == backend_id
                    && fallback_for.is_none_or(|id| self.sidebar()
                        .and_then(|pane| pane.desktop_click.as_ref())
                        .is_some_and(|task| task.abort_handle().id() == id))
                    && self.document_request_is_current(tui, app_server, focused_thread, source)
                {
                    Box::pin(self.open_document(tui, app_server, source, link)).await?;
                }
            }
            AppEvent::OpenModelSidebarDocument { backend, thread_id, document } => {
                let pending = self.threads.sidebars.entry(Some(thread_id)).or_default()
                    .pending_documents.entry(backend).or_default();
                const MAX_PENDING_PER_THREAD: usize = 8;
                pending.retain(|request| request.path != document.path);
                if pending.len() == MAX_PENDING_PER_THREAD {
                    pending.pop_front();
                }
                pending.push_back(document);
                tui.frame_requester().schedule_frame();
            }
            AppEvent::SidebarDocumentResolved { backend_id, parent, source, focused_thread, request, original_path, path, location, } => {
                let requested = self.threads.sidebars.get_mut(&Some(parent))
                    .and_then(|pane| pane.focus_document_request.take_if(|id| *id == request))
                    .is_some();
                if requested {
                    tui.frame_requester().schedule_frame();
                }
                if backend_id == app_server.backend_id()
                    && self.sidebar_parent() == Some(parent)
                    && self.threads.sidebars.contains_key(&Some(parent))
                {
                    // Late opens can add their tabs without taking back the user's focus.
                    let focus = requested
                        && self.document_request_is_current(tui, app_server, focused_thread, source);
                    match path {
                        Ok(path) => Box::pin(self.open_resolved_document(tui, app_server, source, original_path, path, location, focus)).await?,
                        Err(error) if focus => {
                            if let Some(view) = self.view_for_thread_mut(source) {
                                view.chat_widget.add_error_message(format!("Could not open {original_path}: {error}"));
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            AppEvent::SidebarDocumentLoaded { backend_id, parent, tab, request, local_file, result } => {
                let model_load = self.model_preview_load == Some(request);
                if model_load {
                    self.model_preview_load = None;
                    tui.frame_requester().schedule_frame();
                }
                if let Some(doc) = self.threads.sidebars.get_mut(&Some(parent)).and_then(|pane| pane.documents.get_mut(&tab))
                    && doc.backend == backend_id
                {
                    let snapshot = model_load && doc.model_loading() && app_server.backend_id() == backend_id;
                    if snapshot || doc.watch.as_ref().is_some_and(|(id, _)| *id == request) {
                        doc.path_actions.set_local_file(local_file.map(|file| file.for_preview(&result)));
                        doc.loaded(result);
                        tui.frame_requester().schedule_frame();
                    }
                }
            }
            AppEvent::SidebarFilesLoaded { backend_id, parent, request, page } => {
                if backend_id == app_server.backend_id()
                    && let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
                    && pane.files.as_ref().and_then(|files| files.scan.as_ref())
                        .is_some_and(|(id, _)| *id == request)
                {
                    let selected = pane.chat_tabs().file(pane.choice).map(|file| file.path.clone());
                    let Some(files) = pane.files.as_mut() else {
                        return Ok(AppRunControl::Continue);
                    };
                    files.scan = None;
                    if let Some(page) = page {
                        if files.apply_page(page) {
                            pane.restore_file_selection(selected.as_deref());
                            pane.tabs_revision += 1;
                        }
                        self.start_sidebar_files_scan(app_server, parent);
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::SavedSideChatsLoaded { backend_id, parent, request, result } => {
                use crate::app_event::SavedSideChatData;
                use crate::sidebar_chooser::Discovery;
                let displayed = self.selected_backend_id() == backend_id
                    && self.current_displayed_thread_id() == Some(parent);
                let can_cycle = displayed && self.can_cycle_scrollback_chats();
                if let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
                    && let Discovery::Loading { request: pending, backend_id: owner, cycle, .. } = &mut pane.discovery
                    && *pending == request && *owner == backend_id
                {
                    let cycle = std::mem::take(cycle) && can_cycle;
                    match result {
                        _ if backend_id != app_server.backend_id() => pane.set_discovery(Discovery::Idle),
                        Err(error) => {
                            if cycle {
                                self.thread_views.current_mut().chat_widget.add_error_message(format!("Failed to load saved side chats: {error}"));
                            }
                            pane.set_discovery(Discovery::Failed(error));
                        }
                        Ok(SavedSideChatData::LatestPrompts(prompts)) => {
                            pane.latest_prompts = prompts;
                            pane.set_discovery(Discovery::Idle);
                        }
                        Ok(SavedSideChatData::Choices(mut chats)) => {
                            chats.retain(|chat| self.backend_registry.observe(backend_id, chat.id));
                            pane.update_saved_chats(chats);
                            self.refresh_visible_side_chat_prompts(tui, app_server, parent, request);
                            if self.sidebar_parent() == Some(parent) && self.scrollback_side_chats_enabled() {
                                self.sync_side_thread_ui();
                            }
                            if cycle {
                                Box::pin(self.advance_conversation(tui, app_server)).await;
                            }
                        }
                    }
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::OpenSkillsList => {
                self.chat_widget.open_skills_list();
            }
            AppEvent::OpenManageSkillsPopup => {
                self.chat_widget.open_manage_skills_popup();
            }
            AppEvent::SetSkillEnabled { path, enabled } => {
                match crate::config_update::write_skill_enabled(
                    app_server.request_handle(),
                    path.clone(),
                    enabled,
                )
                .await
                {
                    Ok(()) => {
                        self.chat_widget.update_skill_enabled(path, enabled);
                    }
                    Err(err) => {
                        let path_display = path.inferred_native_path_string();
                        self.chat_widget.add_error_message(format!(
                            "Failed to update skill config for {path_display}: {err}"
                        ));
                    }
                }
            }
            AppEvent::SetAppEnabled { id, enabled } => {
                let edits = if enabled {
                    vec![
                        crate::config_update::clear_config_value(
                            crate::config_update::app_scoped_key_path(&id, "enabled"),
                        ),
                        crate::config_update::clear_config_value(
                            crate::config_update::app_scoped_key_path(&id, "disabled_reason"),
                        ),
                    ]
                } else {
                    vec![
                        crate::config_update::replace_config_value(
                            crate::config_update::app_scoped_key_path(&id, "enabled"),
                            serde_json::json!(false),
                        ),
                        crate::config_update::replace_config_value(
                            crate::config_update::app_scoped_key_path(&id, "disabled_reason"),
                            serde_json::json!("user"),
                        ),
                    ]
                };
                match crate::config_update::write_config_batch(app_server.request_handle(), edits)
                    .await
                {
                    Ok(_) => {
                        self.chat_widget.update_connector_enabled(&id, enabled);
                    }
                    Err(err) => {
                        self.chat_widget.add_error_message(format!(
                            "Failed to update app config for {id}: {err}"
                        ));
                    }
                }
            }
            AppEvent::SetHookEnabled { key, enabled } => {
                self.set_hook_enabled(app_server, key, enabled);
            }
            AppEvent::TrustHook { key, current_hash } => {
                self.trust_hook(app_server, key, current_hash);
            }
            AppEvent::TrustHooks { updates } => {
                self.trust_hooks(app_server, updates);
            }
            AppEvent::HookEnabledSet {
                key,
                enabled,
                result,
            } => {
                let queued_enabled = self
                    .pending_hook_enabled_writes
                    .get_mut(&key)
                    .and_then(Option::take);
                let should_apply_result = if let Some(queued_enabled) = queued_enabled
                    && (result.is_err() || queued_enabled != enabled)
                {
                    self.spawn_hook_enabled_write(app_server, key.clone(), queued_enabled);
                    false
                } else {
                    true
                };
                if should_apply_result {
                    self.pending_hook_enabled_writes.remove(&key);
                    if let Err(err) = result {
                        self.chat_widget.add_error_message(err);
                    }
                }
            }
            AppEvent::HookTrusted { result } => {
                if let Err(err) = result {
                    self.chat_widget.add_error_message(err);
                }
            }
            AppEvent::ResolvePermissionProfile { profile_id } => {
                if self.reject_pending_permission_change() {
                    self.chat_widget
                        .retain_input_after_failed_permission_selection();
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                #[cfg(any(target_os = "windows", test))]
                if self.chat_widget.windows_sandbox_local_server
                    && self.windows_sandbox_host() != WindowsSandboxHost::Remote
                    && self.chat_widget.windows_sandbox_config.requirements.is_none()
                    && !self.refresh_windows_sandbox_config(app_server).await
                {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                self.chat_widget
                    .select_permission_profile(&profile_id);
            }
            AppEvent::OpenPermissionsPopup | AppEvent::OpenApprovalsPopup => {
                self.chat_widget.permission_popup_pending = false;
                if self.reject_pending_permission_change() {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                #[cfg(any(target_os = "windows", test))]
                if self.chat_widget.windows_sandbox_local_server
                    && self.windows_sandbox_host() != WindowsSandboxHost::Remote
                    && self.chat_widget.windows_sandbox_config.requirements.is_none()
                    && !self.refresh_windows_sandbox_config(app_server).await
                {
                    self.chat_widget.event_sender().send(AppEvent::SettingsSelectionClosed);
                    return Ok(AppRunControl::Continue);
                }
                if app_server.uses_remote_workspace() {
                    self.chat_widget.request_permission_profiles();
                } else {
                    self.chat_widget.open_approvals_popup();
                }
            }
            AppEvent::OpenReviewBranchPicker(cwd) => {
                self.chat_widget.show_review_branch_picker(&cwd).await;
            }
            AppEvent::OpenReviewCommitPicker(cwd) => {
                self.chat_widget.show_review_commit_picker(&cwd).await;
            }
            AppEvent::OpenReviewCustomPrompt => {
                self.chat_widget.show_review_custom_prompt();
            }
            AppEvent::SubmitUserMessageWithMode {
                text,
                collaboration_mode,
            } => {
                self.chat_widget
                    .submit_user_message_with_mode(text, collaboration_mode);
            }
            AppEvent::ManageSkillsClosed => {
                self.chat_widget.handle_manage_skills_closed();
            }
            AppEvent::FullScreenUserVerificationRequest(request) => {
                let _ = tui.enter_alt_screen();
                self.overlay = Some(Overlay::new_static_with_renderables(
                    vec![crate::bottom_pane::user_verification::prompt_header(&request)],
                    "U S E R  V E R I F I C A T I O N".to_string(),
                    self.keymap.pager.clone(),
                ));
            }
            AppEvent::FullScreenApprovalRequest(request) => match request {
                ApprovalRequest::ApplyPatch(request) => {
                    let _ = tui.enter_alt_screen();
                    let diff_summary = DiffSummary::new(request.changes, request.cwd);
                    self.overlay = Some(Overlay::new_static_with_renderables(
                        vec![diff_summary.into()],
                        "P A T C H".to_string(),
                        self.keymap.pager.clone(),
                    ));
                }
                ApprovalRequest::Exec(request) => {
                    let _ = tui.enter_alt_screen();
                    let full_cmd = strip_bash_lc_and_escape(&request.command);
                    let full_cmd_lines = highlight_bash_to_lines(&full_cmd);
                    self.overlay = Some(Overlay::new_static_with_lines(
                        full_cmd_lines,
                        "E X E C".to_string(),
                        self.keymap.pager.clone(),
                    ));
                }
                ApprovalRequest::Permissions(request) => {
                    let _ = tui.enter_alt_screen();
                    let mut lines = Vec::new();
                    if let Some(environment_id) = request.environment_id {
                        lines.push(Line::from(vec![
                            "Environment: ".into(),
                            environment_id.bold(),
                        ]));
                        lines.push(Line::from(""));
                    }
                    if let Some(reason) = request.reason {
                        lines.push(Line::from(vec!["Reason: ".into(), reason.italic()]));
                        lines.push(Line::from(""));
                    }
                    if let Some(rule_line) =
                        crate::bottom_pane::format_requested_permissions_rule(&request.permissions)
                    {
                        lines.push(Line::from(vec![
                            "Permission rule: ".into(),
                            rule_line.cyan(),
                        ]));
                    }
                    self.overlay = Some(Overlay::new_static_with_renderables(
                        vec![Box::new(Paragraph::new(lines).wrap(Wrap { trim: false }))],
                        "P E R M I S S I O N S".to_string(),
                        self.keymap.pager.clone(),
                    ));
                }
                ApprovalRequest::McpElicitation(request) => {
                    let _ = tui.enter_alt_screen();
                    let paragraph = Paragraph::new(vec![
                        Line::from(vec!["Server: ".into(), request.server_name.bold()]),
                        Line::from(""),
                        Line::from(request.message),
                    ])
                    .wrap(Wrap { trim: false });
                    self.overlay = Some(Overlay::new_static_with_renderables(
                        vec![Box::new(paragraph)],
                        "E L I C I T A T I O N".to_string(),
                        self.keymap.pager.clone(),
                    ));
                }
            },
            AppEvent::FullscreenTranscriptSelected { enabled } => {
                self.save_fullscreen_transcript(enabled).await;
            }
            AppEvent::StatusLineSetup {
                items,
                use_theme_colors,
            } => {
                let ids = items.iter().map(ToString::to_string).collect::<Vec<_>>();
                let items_edit = crate::legacy_core::config::edit::status_line_items_edit(&ids);
                let colors_edit =
                    crate::legacy_core::config::edit::status_line_use_colors_edit(use_theme_colors);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([items_edit, colors_edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        self.local_settings.tui.status_line = Some(ids.clone());
                        self.local_settings.tui.status_line_use_colors = use_theme_colors;
                        self.chat_widget.setup_status_line(items, use_theme_colors);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                    }
                    Err(err) => {
                        let error = format_config_error(&err);
                        tracing::error!(error = %error, "failed to persist status line settings; keeping previous selection");
                        self.request_follow_transcript();
                        let message = format!("Failed to save status line settings: {error}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::StatusLineBranchUpdated { cwd, branch } => {
                self.chat_widget.set_status_line_branch(cwd, branch);
                self.refresh_status_line();
            }
            AppEvent::StatusLineGitSummaryUpdated { task, summary } => {
                self.chat_widget.set_status_line_git_summary(task, summary);
                self.refresh_status_line();
            }
            AppEvent::StatusLineWorkspaceHeadlineUpdated { request_id, result } => {
                if self
                    .chat_widget
                    .set_status_line_workspace_headline(request_id, result)
                {
                    tui.frame_requester().schedule_frame();
                }
            }
            AppEvent::StatusLineSetupCancelled => {
                self.chat_widget.cancel_status_line_setup();
                self.chat_widget.refresh_config_panel(/*notice*/ None);
            }
            AppEvent::TerminalTitleSetup { items } => {
                let ids = items.iter().map(ToString::to_string).collect::<Vec<_>>();
                let edit = crate::legacy_core::config::edit::terminal_title_items_edit(&ids);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        self.local_settings.tui.terminal_title = Some(ids.clone());
                        self.chat_widget.setup_terminal_title(items);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to persist terminal title items; keeping previous selection");
                        self.request_follow_transcript();
                        self.chat_widget.revert_terminal_title_setup_preview();
                        let message = format!("Failed to save terminal title items: {err}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::TerminalTitleSetupPreview { items } => {
                self.chat_widget.preview_terminal_title(items);
            }
            AppEvent::TerminalTitleSetupCancelled => {
                self.chat_widget.cancel_terminal_title_setup();
                self.chat_widget.refresh_config_panel(/*notice*/ None);
            }
            AppEvent::Provider(event) => super::provider::handle(self, tui, app_server, event),
            AppEvent::OpenConfigEditor(handoff) => {
                self.cancel_pending_key_chord();
                if let Err(err) = tui.discard_pending_input_before_interactive_screen() {
                    tracing::warn!(%err, "failed to discard input before opening config editor");
                    self.chat_widget.config_editor_open_failed(format!(
                        "Failed to open setting because terminal input could not be cleared: {err}"
                    ));
                } else {
                    let resume_current_availability =
                        super::resume_config::resume_current_directory_availability(
                            &self.app_server_target,
                            self.environment_manager.as_ref(),
                            self.runtime_working_directory_override
                                .as_deref()
                                .or(self.harness_overrides.cwd.as_deref())
                                .or_else(|| app_server.remote_cwd_override()),
                        );
                    self.chat_widget
                        .open_config_editor(handoff, resume_current_availability);
                    self.chat_widget.refresh_config_panel(/*notice*/ None);
                }
            }
            AppEvent::TestConfigNotification => self.schedule_config_notification_test(),
            AppEvent::SendConfigTestNotification { generation } => {
                self.send_config_notification_test(tui, generation)
            }
            AppEvent::SaveConfigPreference(preference) => {
                self.save_config_preference(tui, preference).await;
            }
            AppEvent::SaveReasoningSummary { backend, summary } => {
                if backend == app_server.backend_id() {
                    self.update_reasoning_summary(app_server, Some(summary)).await;
                }
                tui.frame_requester().schedule_frame();
            }
            AppEvent::RefreshConfigReasoningSummary => {
                self.update_reasoning_summary(app_server, /*requested*/ None).await;
                tui.frame_requester().schedule_frame();
            }
            AppEvent::PersistAgentsOverviewGrouping(grouping) => {
                self.persist_agents_overview_grouping(grouping).await;
            }
            AppEvent::SyntaxThemeSelected { name } => {
                let edit = crate::legacy_core::config::edit::syntax_theme_edit(&name);
                let apply_result = ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([edit])
                    .apply()
                    .await;
                match apply_result {
                    Ok(()) => {
                        // Ensure the selected theme is active in the current
                        // session.  The preview callback covers arrow-key
                        // navigation, but if the user presses Enter without
                        // navigating, the runtime theme must still be applied.
                        if let Some(theme) = crate::render::highlight::resolve_theme_by_name(
                            &name,
                            Some(&self.local_settings.codex_home),
                        ) {
                            crate::render::highlight::set_syntax_theme(theme);
                        }
                        self.sync_tui_theme_selection(name);
                        self.chat_widget.refresh_config_panel(/*notice*/ None);
                        self.refresh_status_line();
                        tui.frame_requester().schedule_frame();
                    }
                    Err(err) => {
                        self.restore_runtime_theme_from_config();
                        self.refresh_status_line();
                        tracing::error!(error = %err, "failed to persist theme selection");
                        self.request_follow_transcript();
                        let message = format!("Failed to save theme: {err}");
                        self.chat_widget.report_config_save_error(message);
                    }
                }
            }
            AppEvent::SyntaxThemePreviewed => {
                self.refresh_status_line();
                tui.frame_requester().schedule_frame();
            }
            AppEvent::OpenKeymapActionMenu { context, action } => {
                self.thread_views.current_mut().chat_widget
                    .open_keymap_action_menu(context, action, &self.keymap);
            }
            AppEvent::OpenKeymapReplaceBindingMenu { context, action } => {
                self.thread_views.current_mut().chat_widget
                    .open_keymap_replace_binding_menu(context, action, &self.keymap);
            }
            AppEvent::OpenKeymapCapture {
                context,
                action,
                intent,
                capture_mode,
            } => {
                self.thread_views.current_mut().chat_widget.open_keymap_capture(
                    context,
                    action,
                    intent,
                    capture_mode,
                    &self.keymap,
                );
            }
            AppEvent::OpenKeymapDebug => {
                self.thread_views.current_mut().chat_widget.open_keymap_debug(&self.keymap);
            }
            AppEvent::KeymapCaptured {
                context,
                action,
                key,
                intent,
            } => {
                self.apply_keymap_capture(app_server, context, action, key, intent)
                    .await;
                self.merge_startup_warnings(tui, &history_cell::StartupWarningsCell::default());
            }
            AppEvent::KeymapCleared { context, action } => {
                self.apply_keymap_clear(context, action).await;
                self.merge_startup_warnings(tui, &history_cell::StartupWarningsCell::default());
            }
            AppEvent::YearRecap(action) => {
                if !crate::uses_remote_workspace_or_environment(
                    &self.app_server_target,
                    &self.environment_manager,
                ) && self.overlay.is_none()
                    && !self.has_queued_startup_protected_request()
                    && !self.chat_widget.has_pending_protected_request()
                {
                    // The player owns keyboard input, including voice mute and stop shortcuts.
                    let voice_active = self.voice_owner_thread_id().is_some();
                    if matches!(action, crate::chatwidget::year_recap::Action::Watch | crate::chatwidget::year_recap::Action::Replay)
                        && (voice_active || self.running_side_thread_id().await.is_some())
                    {
                        self.chat_widget.retire_year_recap();
                        let message = if voice_active {
                            "Stop voice mode before watching your recap from /usage."
                        } else {
                            "A side chat is running. Try again from /usage when it finishes."
                        };
                        self.chat_widget.add_info_message(
                            message.into(),
                            /*hint*/ None,
                        );
                    } else {
                        Box::pin(self.chat_widget.year_recap_action(tui, action, app_server.request_handle())).await;
                    }
                } else {
                    self.chat_widget.retire_year_recap();
                }
            }
            AppEvent::GenerateRecap { thread_id } => {
                if self.current_displayed_thread_id() == Some(thread_id) {
                    if self.chat_widget.is_user_turn_pending_or_running() {
                        self.chat_widget.add_error_message(
                            "Wait for the current task to finish before running /recap.".to_string(),
                        );
                    } else {
                        self.request_recap(app_server, thread_id, RecapTrigger::Manual);
                    }
                }
            }
            AppEvent::CheckRecap { thread_id } => {
                if self.current_displayed_thread_id() == Some(thread_id)
                    && !self.chat_widget.is_user_turn_pending_or_running()
                    && self
                        .recap
                        .should_generate(tokio::time::Instant::now().into_std())
                {
                    self.request_recap(app_server, thread_id, RecapTrigger::Automatic);
                }
            }
            AppEvent::RecapStarted {
                backend_id: _,
                origin,
                thread_id,
                request_id,
                trigger,
                completed_turn_count,
                turn_revision,
                history,
                result,
            } => {
                self.handle_recap_started(
                    app_server,
                    origin.0,
                    recap::RecapRequest {
                        thread_id,
                        request_id,
                        trigger,
                        completed_turn_count,
                        turn_revision,
                    },
                    history,
                    result,
                );
            }
            AppEvent::RecapGenerated {
                backend_id: _,
                thread_id,
                request_id,
                trigger,
                temporary_thread_id,
                completed_turn_count,
                turn_revision,
                result,
            } => {
                self.threads.temporary_structured_requests.remove(&temporary_thread_id);
                if let Some(cell) = self.handle_generated_recap(
                    recap::RecapRequest {
                        thread_id,
                        request_id,
                        trigger,
                        completed_turn_count,
                        turn_revision,
                    },
                    temporary_thread_id,
                    result,
                ) {
                    self.insert_history_cell(tui, Box::new(cell));
                }
            }
        }
        if let Some(model) = sparkle_model {
            self.chat_widget
                .on_sparkle_model_selected_from_picker(&model);
        }
        Ok(AppRunControl::Continue)
    }

    async fn apply_keymap_capture(
        &mut self,
        app_server: &mut AppServerSession,
        context: String,
        action: String,
        key: String,
        intent: crate::app_event::KeymapEditIntent,
    ) {
        let outcome = match crate::keymap_setup::keymap_with_edit(
            &self.local_settings.tui.keymap,
            &self.keymap,
            &context,
            &action,
            &key,
            &intent,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                self.request_follow_transcript();
                self.chat_widget.add_error_message(err);
                return;
            }
        };
        let (keymap_config, bindings, message) = match outcome {
            crate::keymap_setup::KeymapEditOutcome::Updated {
                keymap_config,
                bindings,
                message,
            } => (*keymap_config, bindings, message),
            crate::keymap_setup::KeymapEditOutcome::Unchanged { message } => {
                self.request_follow_transcript();
                self.chat_widget.add_info_message(message, /*hint*/ None);
                return;
            }
        };

        let runtime_keymap = match RuntimeKeymap::for_session(
            &keymap_config,
            self.local_settings.workspace_enabled(&self.config),
        ) {
            Ok(runtime_keymap) => runtime_keymap,
            Err(err) => {
                let params = crate::keymap_setup::build_keymap_conflict_params(
                    context,
                    action,
                    key,
                    intent,
                    err,
                    &self.keymap,
                );
                self.chat_widget.show_selection_view(params);
                return;
            }
        };

        let save = if matches!(self.app_server_target, AppServerTarget::LocalDaemon { .. }) {
            // Let the daemon validate shared config before writing: older daemons may
            // not understand bindings introduced by this TUI, including new defaults.
            app_server
                .request_handle()
                .request_typed::<codex_app_server_protocol::ConfigWriteResponse>(
                    codex_app_server_protocol::ClientRequest::ConfigValueWrite {
                        request_id: app_server.next_request_id(),
                        params: codex_app_server_protocol::ConfigValueWriteParams {
                            key_path: format!("tui.keymap.{context}.{action}"),
                            value: match bindings.as_slice() {
                                [binding] => serde_json::json!(binding),
                                bindings => serde_json::json!(bindings),
                            },
                            merge_strategy: codex_app_server_protocol::MergeStrategy::Replace,
                            file_path: Some(
                                self.local_settings.user_config_path.display().to_string(),
                            ),
                            expected_version: None,
                        },
                    },
                )
                .await
                .map(|_| ())
                .map_err(anyhow::Error::new)
        } else {
            let edit = crate::legacy_core::config::edit::keymap_bindings_edit(
                &context, &action, &bindings,
            );
            ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                .with_edits([edit])
                .apply()
                .await
        };
        match save {
            Ok(()) => {
                self.cancel_pending_key_chord();
                self.local_settings.tui.keymap = keymap_config.clone();
                self.keymap = runtime_keymap.clone();
                self.update_chat_keymap(keymap_config);
                self.sync_side_thread_ui();
                self.chat_widget
                    .return_to_keymap_picker(&context, &action, &runtime_keymap);
                self.request_follow_transcript();
                self.chat_widget.add_info_message(message, /*hint*/ None);
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to persist keymap binding");
                self.request_follow_transcript();
                self.chat_widget
                    .report_config_save_error(format!("Failed to save shortcut: {err}"));
            }
        }
    }

    fn refresh_plugin_mentions_after_config_write(&mut self) {
        self.chat_widget.refresh_plugin_mentions();
        self.chat_widget.submit_op(AppCommand::reload_user_config());
        self.chat_widget
            .refresh_connector_mentions(/*force_refresh*/ true);
    }

    async fn apply_keymap_clear(&mut self, context: String, action: String) {
        let keymap_config = match crate::keymap_setup::keymap_without_custom_binding(
            &self.local_settings.tui.keymap,
            &context,
            &action,
        ) {
            Ok(keymap_config) => keymap_config,
            Err(err) => {
                self.request_follow_transcript();
                self.chat_widget.add_error_message(err);
                return;
            }
        };

        let runtime_keymap = match RuntimeKeymap::for_session(
            &keymap_config,
            self.local_settings.workspace_enabled(&self.config),
        ) {
            Ok(runtime_keymap) => runtime_keymap,
            Err(err) => {
                self.request_follow_transcript();
                self.chat_widget
                    .add_error_message(format!("Failed to refresh shortcuts: {err}"));
                return;
            }
        };

        let edit = crate::legacy_core::config::edit::keymap_binding_clear_edit(&context, &action);
        match ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
            .with_edits([edit])
            .apply()
            .await
        {
            Ok(()) => {
                self.cancel_pending_key_chord();
                self.local_settings.tui.keymap = keymap_config.clone();
                self.keymap = runtime_keymap.clone();
                self.update_chat_keymap(keymap_config);
                self.sync_side_thread_ui();
                self.chat_widget
                    .return_to_keymap_picker(&context, &action, &runtime_keymap);
                self.request_follow_transcript();
                self.chat_widget.add_info_message(
                    format!("Removed custom shortcut for `{context}.{action}`."),
                    /*hint*/ None,
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to clear keymap binding");
                self.request_follow_transcript();
                self.chat_widget
                    .report_config_save_error(format!("Failed to remove shortcut: {err}"));
            }
        }
    }

    pub(super) async fn handle_exit_mode(
        &mut self,
        app_server: &mut AppServerSession,
        mode: ExitMode,
    ) -> AppRunControl {
        self.reconnect.cloud_resume = None;
        self.agents_overview.cloud_rows.reset();
        for (_, task) in std::mem::take(&mut self.threads.dynamic_tool_tasks) {
            let response = crate::dynamic_tools::failure_response(
                "TUI disconnected while handling a dynamic tool call",
            );
            self.queue_tool_reply(task, response);
        }
        let pending = std::mem::take(&mut self.cloud_title_shutdown);
        let _ = pending.send(());
        let _ = tokio::time::timeout(Duration::from_secs(/*secs*/ 3), pending.closed()).await;
        match mode {
            ExitMode::ShutdownFirst | ExitMode::ShutdownAfterInterrupt => {
                // Mark the thread we are explicitly shutting down for exit so
                // its shutdown completion does not trigger agent failover.
                self.pending_shutdown_exit_thread_id = self.current_displayed_thread_id();
                if !self.threads.side_threads.is_empty()
                    && tokio::time::timeout(
                        SHUTDOWN_FIRST_EXIT_TIMEOUT,
                        self.shutdown_side_threads(app_server, /*root*/ None),
                    )
                    .await
                    .is_err()
                {
                    tracing::warn!("timed out waiting for side-conversation shutdown");
                }
                if self.pending_shutdown_exit_thread_id.is_some()
                    || self.voice_owner_thread_id().is_some()
                {
                    // This is a UI escape-hatch budget, not a protocol
                    // deadline. A healthy local thread/unsubscribe round trip
                    // should finish comfortably inside two seconds, while a
                    // longer wait makes Ctrl+C feel broken when the app-server
                    // is already wedged.
                    if tokio::time::timeout(
                        SHUTDOWN_FIRST_EXIT_TIMEOUT,
                        self.shutdown_current_thread(app_server),
                    )
                    .await
                    .is_err()
                    {
                        tracing::warn!("timed out waiting for app-server thread shutdown");
                    }
                }
                self.pending_shutdown_exit_thread_id = None;
                AppRunControl::Exit(if mode == ExitMode::ShutdownAfterInterrupt {
                    ExitReason::TurnInterrupted
                } else {
                    ExitReason::UserRequested
                })
            }
            ExitMode::Immediate => {
                self.stop_realtime_conversation(app_server).await;
                self.pending_shutdown_exit_thread_id = None;
                AppRunControl::Exit(ExitReason::UserRequested)
            }
        }
    }

    pub(super) async fn reset_after_leaving_thread(&mut self, tui: &mut tui::Tui) {
        self.pending_thread_switch_resets += 1;
        self.app_event_tx
            .send(AppEvent::ResetTranscriptForThreadSwitch);
        self.reset_thread_event_state().await;
        let init = self.chatwidget_init_for_forked_or_resumed_thread(
            tui,
            self.config.clone(),
            /*initial_user_message*/ None,
        );
        self.replace_chat_widget(ChatWidget::new_with_app_event(init));
    }

    pub(super) async fn archive_current_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) -> Result<AppRunControl> {
        let Some(thread_id) = self.current_displayed_thread_id() else {
            self.chat_widget
                .add_error_message("A thread must start before it can be archived.".to_string());
            return Ok(AppRunControl::Continue);
        };
        let key = app_server.backend_id().thread(thread_id);
        if self.threads.overview.blocks_archive(key) {
            return Ok(AppRunControl::Continue);
        }
        if self.threads.side_threads.contains_key(&thread_id) {
            self.chat_widget.add_error_message(
                "'/archive' is unavailable in side conversations. Press Ctrl+C to return to the main thread first."
                    .to_string(),
            );
            return Ok(AppRunControl::Continue);
        }

        let show_progress = !self.threads.side_threads.is_empty() && {
            let subtree = self.known_thread_subtree(thread_id);
            self.threads
                .side_threads
                .values()
                .any(|side| subtree.contains(&side.parent_thread_id))
        };
        if show_progress {
            self.chat_widget
                .set_footer_hint_override(Some(vec![("Archiving…".into(), String::new())]));
            // Cleanup waits outside the event loop. Paint before sending its first request.
            if let Err(error) = (|| -> Result<_> {
                let screen_size = tui.prepare_draw_size()?;
                self.handle_draw_pre_render(tui, screen_size)?;
                self.render_chat_widget_frame(tui, screen_size)
            })() {
                tracing::warn!(%error, "failed to render archive progress");
            }
        }
        let cleaned_up = self
            .shutdown_side_threads(app_server, Some(thread_id))
            .await;
        if show_progress {
            self.chat_widget.set_footer_hint_override(/*items*/ None);
        }
        if !cleaned_up {
            return Ok(AppRunControl::Continue);
        }

        if let Err(error) = self
            .stop_voice_for_removed_thread(app_server, thread_id)
            .await
        {
            self.chat_widget
                .add_error_message(format!("Failed to archive current thread: {error}"));
            return Ok(AppRunControl::Continue);
        }

        self.capture_session_inputs().await;
        // Keep the target subscribed and retain its approvals until the archive resolves.
        self.retain_thread_subscriptions();
        self.reset_for_thread_switch(tui)?;
        self.reset_after_leaving_thread(tui).await;
        let mut server = app_server.request_view();
        let targets = HashSet::from([thread_id]);
        self.queue_archive(key, targets, /*unchecked_primary*/ None, async move {
            let result = server
                .thread_archive(thread_id)
                .await
                .map_err(|error| error.to_string());
            (result, None)
        })
        .await;
        self.open_agents_overview(app_server);
        Ok(AppRunControl::Continue)
    }

    fn resume_archive_work(&mut self, key: ThreadKey, input: Option<(ThreadKey, Arc<()>)>) {
        self.resume_tools_after_archive(key.backend_id);
        if let Some((source, hold)) = input
            && self.thread_views.current_key() == Some(source)
        {
            drop(hold);
            self.chat_widget.maybe_send_next_queued_input();
        }
    }

    pub(super) async fn queue_archive(
        &mut self,
        key: ThreadKey,
        targets: HashSet<ThreadId>,
        unchecked_primary: Option<ThreadId>,
        operation: impl Future<Output = (Result<(), String>, Option<OverviewRemoval>)> + Send + 'static,
    ) {
        let tx = self.saved_openings.tx.clone();
        let (pending, outcome_tx) = self.threads.overview.start_archive(key, targets);
        pending.unchecked_primary = unchecked_primary;
        // Continue processing turn events without sending the next queued input.
        if let Some(source) = self.thread_views.current_key()
            && source.backend_id == key.backend_id
            && pending.protects(&source.thread_id)
        {
            let widget = &mut self.thread_views.current_mut().chat_widget;
            pending.input_hold = Some((source, widget.pause_input_for_resume_handoff()));
        }
        let mut archive = Box::pin(async move {
            let (result, overview) = operation.await;
            let detached = overview.as_ref().and_then(|removal| removal.detached);
            let _ = outcome_tx.send(result.clone().map(|()| detached));
            let (backend_id, thread_id) = (key.backend_id, key.thread_id);
            tx.send(AppEvent::ArchiveFinished {
                backend_id,
                thread_id,
                result,
                overview,
            });
        });
        // Start queueing the archive before the overview starts its refresh.
        if futures::poll!(archive.as_mut()).is_pending() {
            tokio::spawn(archive);
        }
    }

    pub(super) async fn delete_current_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) -> Result<AppRunControl> {
        let Some(thread_id) = self.current_displayed_thread_id() else {
            self.chat_widget
                .add_error_message("A thread must start before it can be deleted.".to_string());
            return Ok(AppRunControl::Continue);
        };
        if self.threads.side_threads.contains_key(&thread_id) {
            self.chat_widget.add_error_message(
                "'/delete' is unavailable in side conversations. Press Ctrl+C to return to the main thread first."
                    .to_string(),
            );
            return Ok(AppRunControl::Continue);
        }

        if !self
            .shutdown_side_threads(app_server, Some(thread_id))
            .await
        {
            return Ok(AppRunControl::Continue);
        }

        let result = async {
            self.stop_voice_for_removed_thread(app_server, thread_id)
                .await?;
            app_server
                .delete_thread_with_saved_side_chats(thread_id)
                .await
        }
        .await;
        Ok(match result {
            Ok(()) => {
                self.track_agents_overview_notification(&ServerNotification::ThreadDeleted(
                    codex_app_server_protocol::ThreadDeletedNotification {
                        thread_id: thread_id.to_string(),
                    },
                ));
                self.discard_thread_local_state(thread_id).await;
                self.threads
                    .input_states
                    .remove(&self.thread_view_key(thread_id));
                self.threads.overview.dispatched_requests.remove(&thread_id);
                self.reset_for_thread_switch(tui)?;
                self.detach_current_thread_for_navigation(app_server, /*destination*/ None)
                    .await;
                self.reset_after_leaving_thread(tui).await;
                self.open_agents_overview(app_server);
                AppRunControl::Continue
            }
            Err(err) => {
                self.chat_widget
                    .add_error_message(format!("Failed to delete current thread: {err:#}"));
                AppRunControl::Continue
            }
        })
    }
}
