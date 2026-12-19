//! TUI-only out-of-process reconnection. Each attempt initializes a fresh client and rejoins existing
//! threads using ordinary resume/history semantics. Confirmed submissions are reconciled before
//! unsent queues resume; uncertain submissions and old async completions remain quarantined.

use super::*;
use crate::app_server_session::ResumeModelSettings;
use crate::app_server_session::is_server_shutting_down_error;
use crate::dynamic_tools_mcp::ThreadToolTransport;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ReconnectPresentation {
    #[default]
    Conversation,
    Overview,
    Startup(tokio::time::Instant),
}

#[derive(Default)]
pub(super) struct ReconnectState {
    pub(super) startup_cloud_losses: HashMap<
        (crate::backend_id::BackendId, ThreadId),
        Box<codex_app_server_protocol::ErrorNotification>,
    >,
    pub(super) interrupted_daybreak_switch: Option<(crate::backend_id::ThreadKey, String)>,
    pub(super) offline: bool,
    pub(super) failed: bool,
    pub(super) presentation: ReconnectPresentation,
    pub(super) seen_version_notice: Option<String>,
    pub(super) cloud_resume: Option<super::resume_preparation::CloudResume>,
}

pub(super) struct Reconnected {
    pub(super) session: AppServerSession,
    bootstrap: AppServerBootstrap,
    thread: Option<AppServerStartedThread>,
    archived_thread: Option<ThreadId>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "retain logical ownership across connection replacement"
)]
pub(super) async fn reconnect(
    backend_id: crate::backend_id::BackendId,
    target: AppServerTarget,
    config: Config,
    local_settings: crate::local_settings::LocalSettings,
    statusline_enabled_at_startup: bool,
    thread_id: Option<ThreadId>,
    interrupted_daybreak_switch: Option<(crate::backend_id::ThreadKey, String)>,
    remote_cwd: Option<PathBuf>,
    task_tools: ThreadToolTransport,
    presentation: ReconnectPresentation,
) -> Result<Reconnected> {
    if matches!(target, AppServerTarget::Cloud) {
        color_eyre::eyre::bail!("Reopen Codex to reconnect the cloud backend.");
    }
    let mode = target.thread_params_mode();
    if matches!(target, AppServerTarget::Embedded) {
        color_eyre::eyre::bail!("in-process sessions have no connection to restore");
    }
    if let ThreadToolTransport::Mcp(server) = &task_tools {
        server.suspend();
    }
    if presentation == ReconnectPresentation::Conversation && thread_id.is_none() {
        color_eyre::eyre::bail!(
            "The initial thread may have been created, but its ID was not received. Nothing was retried. Your prompt is editable; inspect your tasks before relaunching."
        );
    }
    // Connecting already has transport deadlines. Give healthy history/inventory hydration one
    // shared budget instead of repeatedly discarding its progress on a short per-attempt timer.
    let deadline = match presentation {
        ReconnectPresentation::Startup(deadline) => deadline,
        ReconnectPresentation::Conversation | ReconnectPresentation::Overview => {
            tokio::time::Instant::now() + Duration::from_secs(/*secs*/ 120)
        }
    };
    // Track only the stage. Transport errors can contain endpoint credentials.
    let mut stage = "connecting to the server";
    for delay in [0, 1, 2, 4].into_iter().chain(std::iter::repeat(/*elt*/ 8)) {
        let attempt = async {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            stage = "connecting to the server";
            let client = target.connect_session(&config).await?;
            let mut session = AppServerSession::new(backend_id, client, mode)
                .with_local_codex_home(&config.codex_home)
                .with_remote_cwd_override(remote_cwd.clone())
                .with_thread_tool_transport(task_tools.clone());
            stage = "loading session settings";
            let bootstrap = session.bootstrap(&config).await?;
            let (thread, archived_thread) = if let Some(thread_id) = thread_id {
                stage = "resuming the conversation";
                match session
                    .resume_thread(
                        &local_settings,
                        config.clone(),
                        thread_id,
                        ResumeModelSettings::Reconnect,
                    )
                    .await
                {
                    Ok(mut thread) => {
                        // A lost model-update reply may still mean success. Only undo the
                        // opt-in if the resumed thread is still on the original model.
                        if let Some((key, original_model)) = &interrupted_daybreak_switch
                            && *key == backend_id.thread(thread_id)
                            && thread.session.model == *original_model
                            && thread.session.daybreak_enabled
                        {
                            stage = "restoring Daybreak settings";
                            session
                                .thread_metadata_update_daybreak(thread_id, /*enabled*/ false)
                                .await?;
                            thread.session.daybreak_enabled = false;
                        }
                        (Some(thread), None)
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Transport { .. })
                        ) =>
                    {
                        return Err(error);
                    }
                    // Draining servers and unloading threads both reject resume temporarily.
                    Err(error)
                        if matches!(
                            error.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Server { method, source })
                                if method == "thread/resume" && source.code == -32600
                                    && (is_server_shutting_down_error(source)
                                        || source.message.starts_with(&format!("thread {thread_id} is closing;")))
                        ) =>
                    {
                        return Err(error);
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Server { method, source })
                                if method == "thread/resume" && source.code == -32600
                                    && source.message.starts_with(&format!("session {thread_id} is archived. "))
                        ) =>
                    {
                        (None, Some(thread_id))
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<TypedRequestError>(),
                            Some(TypedRequestError::Server { source, .. }) if source.code == -32600
                        ) || presentation == ReconnectPresentation::Overview =>
                    {
                        (None, None)
                    }
                    Err(error) => return Err(error),
                }
            } else {
                (None, None)
            };
            Ok::<_, color_eyre::Report>(Reconnected {
                session,
                bootstrap,
                thread,
                archived_thread,
            })
        };
        let result = tokio::time::timeout_at(deadline, attempt).await;
        match result {
            Ok(Ok(mut connected)) => {
                // A slow policy read can disable the provider, but must never discard a
                // resumed conversation when the shared reconnect deadline expires.
                let check = connected.bootstrap.check_managed_statusline(
                    &mut connected.session,
                    statusline_enabled_at_startup,
                );
                if tokio::time::timeout_at(deadline, check).await.is_err() {
                    connected.bootstrap.required_statusline_enabled = Some(false);
                }
                return Ok(connected);
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
    }
    tracing::warn!(stage, "automatic reconnect timed out");
    color_eyre::eyre::bail!("Automatic reconnect timed out while {stage}.");
}

impl App {
    pub(super) fn prepare_reconnect(
        &self,
        session: &AppServerSession,
    ) -> impl Future<Output = Result<Reconnected>> + use<> {
        reconnect(
            session.backend_id(),
            self.app_server_target.clone(),
            self.config.clone(),
            self.local_settings.clone(),
            self.chat_widget.statusline_feature_enabled,
            self.reconnect_thread_id(),
            self.reconnect.interrupted_daybreak_switch.clone(),
            session.remote_cwd_override().map(Path::to_path_buf),
            session.thread_tool_transport(),
            self.reconnect.presentation,
        )
    }

    pub(crate) fn is_offline(&self) -> bool {
        self.reconnect.offline
    }

    pub(super) fn thread_unavailable(&self, id: ThreadId) -> bool {
        !matches!(self.app_server_target, AppServerTarget::Embedded)
            && self
                .threads
                .thread_event_channels
                .get(&id)
                .is_some_and(|channel| channel.attachment() != ThreadEventAttachment::Live)
    }

    pub(super) fn recover_transport_error(&mut self, error: &color_eyre::Report) -> bool {
        let disconnected = matches!(
            error.downcast_ref::<TypedRequestError>(),
            Some(TypedRequestError::Transport { .. })
        );
        disconnected && self.begin_reconnect()
    }

    pub(super) fn begin_reconnect(&mut self) -> bool {
        self.pending_startup_thread_start = false;
        self.begin_reconnect_inner(/*preserve_startup_input*/ false)
    }

    pub(super) fn begin_reconnect_for_rejected_startup(&mut self) -> bool {
        if matches!(
            self.reconnect.presentation,
            ReconnectPresentation::Startup(_)
        ) {
            self.begin_reconnect();
            self.reconnect_failed();
            return true;
        }
        self.begin_reconnect_inner(/*preserve_startup_input*/ true)
    }

    pub(super) fn reconnect_failed(&mut self) {
        self.reconnect.failed = true;
        let can_retry = self.can_retry_reconnect();
        self.chat_widget.reconnect_failed(can_retry);
        if let Ok(mut state) = self.agents_overview.view_state.lock() {
            state.connection_notice = Some(self.offline_overview_notice());
        }
    }

    pub(super) fn confirm_reconnect_exit(&mut self) {
        // The picker can take focus mid-keystroke, and drafts may be parked in other views.
        let confirmation = SelectionViewParams {
            view_id: Some(ChatWidget::RECONNECT_DISCARD_VIEW_ID),
            title: Some("Exit Codex?".into()),
            subtitle: Some("Any unsent work will be lost.".into()),
            allow_input_when_disconnected: true,
            items: vec![
                SelectionItem {
                    name: "Stay in Codex".into(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Discard and exit".into(),
                    actions: vec![Box::new(|tx| {
                        tx.send(AppEvent::Exit(ExitMode::ShutdownFirst))
                    })],
                    dismiss_on_select: true,
                    require_explicit_confirmation: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::picker()
        };
        self.chat_widget
            .replace_selection_view_if_present(ChatWidget::RECONNECT_VIEW_ID, confirmation);
    }

    pub(super) fn offline_overview_notice(&self) -> &'static str {
        if self.can_retry_reconnect() {
            "Offline — Ctrl+R to retry"
        } else if self.reconnect.failed {
            "Reconnect failed — agent list is stale; relaunch to retry"
        } else {
            "Reconnecting — agent list is stale"
        }
    }

    pub(super) fn can_retry_reconnect(&self) -> bool {
        self.reconnect.offline
            && self.reconnect.failed
            && matches!(
                self.app_server_target,
                AppServerTarget::LocalDaemon { .. } | AppServerTarget::Remote { .. }
            )
            && match self.reconnect.presentation {
                ReconnectPresentation::Conversation => self.reconnect_thread_id().is_some(),
                ReconnectPresentation::Overview => true,
                ReconnectPresentation::Startup(_) => false,
            }
    }

    pub(super) fn leave_reconnect_overview(&mut self) {
        // Without a conversation to resume, even a dismissed picker needs overview recovery.
        if self.reconnect.presentation == ReconnectPresentation::Overview
            && self.reconnect_thread_id().is_some()
        {
            self.reconnect.presentation = ReconnectPresentation::Conversation;
        }
    }

    // Let the event loop start a fresh bounded attempt without pausing input again.
    pub(super) fn retry_reconnect(&mut self) {
        if self.agents_overview_has_focus() {
            self.reconnect.presentation = ReconnectPresentation::Overview;
        } else {
            self.leave_reconnect_overview();
        }
        self.reconnect.failed = false;
        self.chat_widget.show_reconnecting();
        if let Ok(mut state) = self.agents_overview.view_state.lock() {
            state.connection_notice = Some(self.offline_overview_notice());
        }
    }

    pub(super) fn reconnect_thread_id(&self) -> Option<ThreadId> {
        // Dot rooms are independent of app-server conversations. Resume the parked coding thread.
        if self.chat_widget.dot_room.is_some() {
            return self.threads.dots.origin;
        }
        self.current_displayed_thread_id()
    }

    fn begin_reconnect_inner(&mut self, preserve_startup_input: bool) -> bool {
        if matches!(self.app_server_target, AppServerTarget::Embedded) {
            return false;
        }
        if !self.reconnect.offline {
            #[cfg(target_os = "windows")]
            if self.windows_sandbox_setup_is_local()
                && let Some(message) = self.chat_widget.initial_user_message.take()
            {
                self.chat_widget.restore_user_message_to_composer(message);
            }
            let backend_id = self.selected_backend_id();
            if self
                .voice_owner_thread_id()
                .is_some_and(|thread| self.thread_view_key(thread).backend_id == backend_id)
            {
                if let Some(owner) = self.background_voice.as_mut() {
                    owner.record_realtime_disconnect_failure();
                    owner.reset_realtime_conversation();
                }
                self.retire_background_voice();
            }
            self.saved_openings.abandon();
            for pane in self.threads.sidebars.values_mut() {
                pane.invalidate_discovery(Some(backend_id));
            }
            if let Some(pane) = self.threads.sidebars.get_mut(&self.sidebar_parent()) {
                pane.opening = None;
            }
            self.reconnect.offline = true;
            self.chat_widget.config_panel_reasoning_summary = None;
            self.chat_widget.refresh_config_panel(/*notice*/ None);
            self.account_email_request_id = None;
            // Cached blank sessions are usable only while this connection owns a subscription.
            self.threads.overview.blank_sessions.retain(|id, _| {
                self.backend_registry
                    .owner(*id)
                    .is_some_and(|owner| owner != backend_id)
            });
            self.reconnect.failed = false;
            if self.pending_server_version_notice.take().is_some() {
                self.reconnect.seen_version_notice = None;
                self.update_server_version_overview_notice(
                    CODEX_CLI_VERSION,
                    /*server_version*/ None,
                );
            }
            self.cancel_pending_key_chord();
            // Offline dispatch drops LaunchExternalEditor. Release its input hold too.
            #[cfg(windows)]
            self.chat_widget
                .set_external_editor_state(ExternalEditorState::Closed);
            self.overlay = None;
            self.commit_animation = None;
            self.clear_recap_request(crate::app_event::RecapTrigger::Manual);
            self.disconnect_backend(backend_id);
            self.cancel_agents_overview_refresh(backend_id);
            self.reset_agents_overview_discovery(backend_id);
            let registry = &self.backend_registry;
            let other_backend =
                |id: &ThreadId| registry.owner(*id).is_some_and(|owner| owner != backend_id);
            self.threads
                .overview
                .refresh_notifications
                .retain(|id, _| other_backend(id));
            self.threads
                .overview
                .usage
                .retain(|id, _| other_backend(id));
            self.threads
                .overview
                .activity
                .retain(|id, _| other_backend(id));
            self.threads
                .overview
                .last_messages
                .retain(|id, _| other_backend(id));
            self.agents_overview.pending_usage = None;
            self.agents_overview.usage_disabled = false;
            self.statusline_picker = None;
            self.chat_widget
                .dismiss_provider_view(super::statusline_picker::PICKER);
            self.reconnect.presentation = if self
                .chat_widget
                .selected_index_for_active_view(agents_overview::AGENTS_OVERVIEW_VIEW_ID)
                .is_some()
                || (self.current_displayed_thread_id().is_none()
                    && self.overview_selected_index().is_some())
            {
                ReconnectPresentation::Overview
            } else {
                if !self
                    .chat_widget
                    .active_view_accepts_input_when_disconnected()
                {
                    self.chat_widget.handle_restricted_key(
                        KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
                        RestrictedInputMode::Disconnected,
                    );
                }
                ReconnectPresentation::Conversation
            };
            if self.chat_widget.dot_room.is_some() && self.threads.dots.origin.is_none() {
                self.reconnect.presentation = ReconnectPresentation::Overview;
            }
            if (self.agents_overview.workspace.is_open()
                || self.reconnect.presentation == ReconnectPresentation::Overview)
                && let Ok(mut state) = self.agents_overview.view_state.lock()
            {
                state.connection_notice = Some(self.offline_overview_notice());
            }
            if preserve_startup_input {
                // Draining admission never reopens. Wait for this connection to close before
                // reconnecting, then give the ordinary startup path one more attempt.
                self.reconnect.presentation = ReconnectPresentation::Startup(
                    tokio::time::Instant::now() + Duration::from_secs(/*secs*/ 120),
                );
                self.chat_widget.pause_for_rejected_startup();
            } else {
                self.chat_widget.pause_for_disconnect();
            }
            self.startup_pending_protected_request = false;
            self.abort_all_thread_event_listeners();
            self.cancel_dynamic_tools_for_backend(backend_id);
        }
        true
    }

    pub(super) fn bind_backend_workspace(
        &mut self,
        app_server: &AppServerSession,
        search_dir: PathBuf,
    ) {
        self.bind_cloud_account_skills(app_server.backend_id());
        self.chat_widget.snapshot_local_images = self.app_server_target.uses_remote_workspace();
        self.chat_widget.thread_params_mode = app_server.thread_params_mode();
        self.chat_widget.app_server_path_convention = app_server.path_convention();
        self.chat_widget.pending_cloud_turn_settings = app_server.pending_cloud_turn_settings();
        self.thread_views
            .current_mut()
            .chat_widget
            .set_local_worktree_operations(!crate::uses_remote_workspace_or_environment(
                &self.app_server_target,
                self.environment_manager.as_ref(),
            ));
        self.chat_widget.windows_sandbox_local_server =
            !self.app_server_target.uses_remote_workspace()
                && app_server.app_server_platform_os() == Some("windows");
        self.chat_widget.remote_connection =
            crate::status::remote_connection::remote_connection_status_value(
                &self.app_server_target,
                app_server.server_version(),
            );
        self.workspace_command_runner = Some(Arc::new(AppServerWorkspaceCommandRunner::new(
            app_server.request_handle(),
        )));
        self.file_search.bind(
            search_dir,
            self.thread_views.current().chat_widget.event_sender(),
        );
    }

    /// Retire callbacks from the old connection while live peers keep emitting
    /// transcript updates into the replacement receiver.
    pub(super) fn rotate_event_receiver(
        &mut self,
        receiver: &mut mpsc::UnboundedReceiver<AppEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.app_event_tx.system_sleep.replace(tx.clone());
        self.app_event_tx = self.app_event_tx.new_scope(tx.clone());
        self.pending_thread_switch_resets = 0;
        self.retain_views_for_reset(/*keep_subscribed_views*/ false);
        let selected = self.thread_views.current_key();
        let backend = self.selected_backend_id();
        let mut retained = Vec::new();
        for (key, view) in self.thread_views.iter_mut() {
            if key != selected
                && let Some(key) = key
            {
                if key.backend_id != backend && self.threads.retains_side_view(key, view) {
                    retained.push(view.chat_widget.event_sender());
                } else {
                    view.chat_widget.rebind_parked_view(&self.app_event_tx, key);
                }
            }
        }
        AppEventSender::migrate_views(&retained, receiver, &tx);
        *receiver = rx;
    }

    pub(super) async fn finish_reconnect(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        app_event_rx: &mut mpsc::UnboundedReceiver<AppEvent>,
        connected: Reconnected,
        client_version: &str,
    ) -> Result<()> {
        // Keep input paused while the disconnected view is replaced so its keys cannot reach the
        // restored composer. The final drain below drops anything typed during the handoff.
        let discard_replaced_view_input = self.chat_widget.cancel_active_disconnected_view();
        if discard_replaced_view_input {
            tui.pause_events();
        }
        let Reconnected {
            mut session,
            bootstrap,
            thread,
            archived_thread,
        } = connected;
        session.model_provider_override = self.harness_overrides.model_provider.clone();
        let selected = self.overview_selected_thread_id();
        let displayed = self.reconnect_thread_id();
        // Older daemons apply a preset on the next turn. A reconnect can lose it.
        let unconfirmed_preset = thread.as_ref().is_some_and(|started| {
            let active = self
                .chat_widget
                .config_ref()
                .permissions
                .active_permission_profile();
            let confirmed = self
                .chat_widget
                .confirmed_permissions
                .as_ref()
                .and_then(|p| p.active.as_ref());
            active != started.session.active_permission_profile && active.as_ref() != confirmed
        });
        let mut input = self.chat_widget.capture_thread_input_state();
        let left_dot = self.chat_widget.dot_room.is_some();
        if left_dot {
            input = if let Some(channel) =
                displayed.and_then(|id| self.threads.thread_event_channels.get(&id))
            {
                channel.store.lock().await.input_state.clone()
            } else {
                None
            };
        }
        if let Some(input) = input.as_mut() {
            input.reconnect_pending = true;
        }
        self.save_active_thread_state().await;
        self.rotate_event_receiver(app_event_rx);
        // Snapshot completions target the discarded receiver, even on the same backend.
        self.model_preview_load = None;
        self.retain_unconfirmed_dot_sends();
        self.backtrack.revert_queued = false;
        for (parent, pane) in &mut self.threads.sidebars {
            pane.desktop_click = None;
            pane.focus_document_request = None;
            pane.agents.pending_link = None;
            if let Some(tab) = pane.diff_tab() {
                pane.remove_document(tab);
            }
            for (tab, doc) in &mut pane.documents {
                if let Some(parent) = parent
                    && doc.backend == session.backend_id()
                    && !doc.model_loading()
                {
                    doc.subscribe(*tab, *parent, &session, self.app_event_tx.clone());
                } else {
                    doc.connection_replaced();
                }
            }
            if let Some(files) = &mut pane.files {
                files.connection_replaced();
            }
        }
        // The old timer targets the discarded channel, so a new preview can be scheduled.
        self.config_notification_test_pending = None;
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connection_notice = None;
            state.restart_history_search();
            if state.creating_worktree {
                state.creating_worktree = false;
                self.pending_managed_worktree_creation = false;
            }
        }
        self.agents_mut().picker_refresh = None;
        self.agents_mut().backfilled = false;
        self.rate_limit_refresh_state.invalidate_recovery();
        session.inherit_task_tool_capabilities(app_server);
        *app_server = session;
        #[cfg(any(target_os = "windows", test))]
        let interrupted_windows_setup = self.windows_sandbox.pending_setup.take().is_some();
        #[cfg(any(target_os = "windows", test))]
        {
            if interrupted_windows_setup {
                self.windows_sandbox.setup_started_at = None;
                self.chat_widget.clear_windows_sandbox_setup_status();
                self.chat_widget.windows_sandbox_elevated_setup_complete = false;
            }
        }
        self.chat_widget.windows_sandbox_host = WindowsSandboxHost::Unknown;
        self.chat_widget.requires_openai_auth = bootstrap.requires_openai_auth;
        let managed_daemon = self
            .chat_widget
            .remote_connection
            .as_ref()
            .is_some_and(|connection| connection.is_managed_daemon);
        self.bind_backend_workspace(app_server, self.config.cwd.to_path_buf());
        self.chat_widget.statusline_blocked_by_policy =
            bootstrap.required_statusline_enabled == Some(false);
        if let Some(connection) = &mut self.chat_widget.remote_connection {
            connection.is_managed_daemon = connection.is_local_daemon && managed_daemon;
        }
        self.model_catalog = Arc::new(
            ModelCatalog::new(bootstrap.available_models, bootstrap.catalog_provider)
                .for_backend(app_server.backend_id(), &mut self.provider_writes)
                .with_collaboration_modes(bootstrap.collaboration_modes),
        );
        let interrupted_overview_owner =
            self.agents_overview.active_refresh.map(|(_, owner)| owner);
        if let Some(owner) = interrupted_overview_owner {
            self.cancel_agents_overview_refresh(owner);
        }
        let reconnecting = app_server.backend_id();
        // The old connection owned these subscriptions. Finish local cleanup without
        // unsubscribing any thread that was just resumed on the new connection.
        for (key, release) in &mut self.threads.overview.pending_blank_releases {
            if key.backend_id == reconnecting {
                *release = agents_overview::BlankRelease::Released;
            }
        }
        self.threads.forget_parked_stores(reconnecting);
        // The displayed task was resumed above. Keep offscreen selections pending until those
        // tasks can be resumed from the server too; their old confirmations cannot arrive.
        if let Some(id) = displayed {
            let pending = self.threads.pending_server_profiles.remove(&id);
            let requested = self
                .threads
                .overview
                .requested_permission_profiles
                .remove(&id);
            if pending.is_some() || requested.is_some() {
                self.clear_runtime_permission_overrides();
            }
        }
        let registry = &self.backend_registry;
        self.threads
            .pending_app_server_requests
            .retain_threads(|id| {
                ThreadId::from_string(id)
                    .ok()
                    .and_then(|id| registry.owner(id))
                    .is_some_and(|owner| owner != reconnecting)
            });
        self.thread_views.current_mut().startup_events.clear();
        self.reconnect.startup_cloud_losses.clear();
        self.pending_plugin_enabled_writes.clear();
        self.pending_hook_enabled_writes.clear();
        self.threads
            .temporary_structured_requests
            .retain(|thread, _| {
                registry
                    .owner(*thread)
                    .is_some_and(|owner| owner != reconnecting)
            });
        self.threads
            .pending_thread_titles
            .retain(|(thread, _), cancellation| {
                if registry
                    .owner(*thread)
                    .is_some_and(|owner| owner != reconnecting)
                {
                    true
                } else {
                    cancellation.cancel();
                    false
                }
            });
        self.threads
            .overview
            .dispatched_requests
            .retain(|thread, _| {
                registry
                    .owner(*thread)
                    .is_some_and(|owner| owner != reconnecting)
            });
        for (key, input) in &mut self.threads.input_states {
            if key.backend_id == reconnecting {
                input.reconnect_pending = true;
            }
        }
        self.pending_startup_thread_start = matches!(
            self.reconnect.presentation,
            ReconnectPresentation::Startup(_)
        );
        // Move cached UI state into fresh channels. Old producers retain the old sender/store,
        // so their late requests cannot leak into recovery. Background threads attach on selection.
        for (&thread_id, channel) in &mut self.threads.thread_event_channels {
            if registry
                .owner(thread_id)
                .is_some_and(|owner| owner != reconnecting)
            {
                continue;
            }
            let mut replacement = ThreadEventChannel::new(THREAD_EVENT_CHANNEL_CAPACITY);
            replacement.archived = channel.archived || archived_thread == Some(thread_id);
            replacement.backend_id = channel.backend_id;
            if !replacement.archived
                && channel.attachment() == ThreadEventAttachment::ExternalWriter
            {
                replacement.mark_external_writer();
            } else {
                replacement.mark_replay_only();
            }
            let mut store = std::mem::replace(
                &mut *channel.store.lock().await,
                ThreadEventStore::new(THREAD_EVENT_CHANNEL_CAPACITY),
            );
            store.pending_interactive_replay = Default::default();
            store.pending_interrupt_turn_id = None;
            if let Some(session) = &mut store.session {
                session.read_only_history = true;
            }
            store.retain_notifications();
            if let Some(input) = store.input_state.as_mut() {
                input.reconnect_pending = true;
            }
            *replacement.store.lock().await = store;
            *channel = replacement;
        }
        if let Some(id) = self.current_displayed_thread_id()
            && let Some(mut input) = input.clone()
        {
            input.reconnect_pending = true;
            self.threads
                .input_states
                .insert(reconnecting.thread(id), input);
        }
        if let Some(started) = thread {
            let id = started.session.thread_id;
            self.runtime_approval_policy_override = self
                .runtime_approval_policy_override
                .filter(|policy| policy.policy() == started.session.approval_policy);
            self.runtime_approvals_reviewer_override = self
                .runtime_approvals_reviewer_override
                .filter(|reviewer| *reviewer == started.session.approvals_reviewer);
            self.runtime_permission_profile_override = None;
            self.threads.input_states.remove(&reconnecting.thread(id));
            if started
                .turns
                .iter()
                .any(|turn| turn.status == TurnStatus::InProgress)
            {
                self.agents_mut().mark_running(id);
            } else {
                self.agents_mut().mark_stopped(id);
            }
            if self.root_thread_id() == Some(id) {
                self.restore_sidebar_agent_outcomes(
                    id,
                    &started.turns,
                    super::sidebar_subagents::OutcomeReplay::Reconnect,
                );
            }
            if started.blocks_direct_input {
                self.agents_mut().mark_parent_owned(id);
            }
            let mut channel = ThreadEventChannel::new(THREAD_EVENT_CHANNEL_CAPACITY);
            channel.backend_id = Some(app_server.backend_id());
            {
                let mut store = channel.store.lock().await;
                store.set_session(started.session, started.turns);
                store.input_state = input.clone();
            }
            self.threads.thread_event_channels.insert(id, channel);
        }
        if let Some(id) = displayed
            && let Some(snapshot) = self.snapshot_for_replay(id).await
        {
            self.recap.seed_from_turns(&snapshot.turns, Instant::now());
            if let Err(err) = self
                .render_thread_snapshot(
                    tui, app_server, id, snapshot, /*resume_restored_queue*/ false,
                )
                .await
            {
                if discard_replaced_view_input
                    && let Err(drain_err) = tui.discard_pending_input_before_interactive_screen()
                {
                    tracing::warn!(%drain_err, "failed to discard input after reconnecting");
                }
                return Err(err);
            }
            self.config = self.chat_widget.config_ref().clone();
            if !self.thread_unavailable(id) && !self.chat_widget.is_read_only_view() {
                self.adopt_attached_permissions(id);
            }
            if self.thread_unavailable(id) && !self.chat_widget.is_read_only_view() {
                self.agents_mut().mark_stopped(id);
                self.chat_widget.pause_unavailable_thread();
                self.chat_widget.add_info_message("This conversation is unavailable. Its cached transcript and draft remain here; input is paused. Open the agent picker or return to the parent to continue.".into(), /*hint*/ None);
            } else {
                self.schedule_recap_check(id, Instant::now());
            }
        } else {
            self.thread_views.detach();
            self.task_root = None;
            self.park_dot();
            let init = self.chatwidget_init_for_forked_or_resumed_thread(
                tui,
                self.config.clone(),
                /*initial_user_message*/ None,
            );
            self.replace_chat_widget(ChatWidget::new_with_app_event(init));
            self.chat_widget.restore_reconnected_input(input, &[]);
        }
        self.refresh_pending_thread_approvals().await;
        // Discover tasks whose notifications were missed, without clearing retained rows.
        // A hidden overview performs this discovery when it is next opened.
        self.reset_agents_overview_discovery(app_server.backend_id());
        self.backend_registry.connect(app_server);
        if self.agents_overview.workspace.is_open() {
            self.repaint_agents_overview();
        } else if self.reconnect.presentation == ReconnectPresentation::Overview {
            let threads = self
                .threads
                .overview
                .threads
                .values()
                .flatten()
                .cloned()
                .collect();
            let view = self.agents_overview_view(threads, selected);
            self.chat_widget.show_bottom_pane_view(Box::new(view));
            // The Overview survived request cleanup, but terminal typeahead may have survived too.
            if self.startup_protected_input_boundary {
                self.render_startup_frame(tui, app_event_rx)?;
            }
        }
        #[cfg(any(target_os = "windows", test))]
        if interrupted_windows_setup {
            self.chat_widget.add_error_message(
                "Windows sandbox setup was interrupted. Restart Codex before using Agent mode."
                    .to_string(),
            );
        }
        // Only accept fresh task-tool calls once this connection and its event queue are adopted.
        let sender = self.backend_completion_sender(app_server.backend_id());
        if let ThreadToolTransport::Mcp(server) = app_server.thread_tool_transport() {
            server.reconnect(app_server.request_handle(), sender);
        }
        self.reconnect.interrupted_daybreak_switch = None;
        self.reconnect.offline = false;
        if self.chat_widget.refresh_config_panel(/*notice*/ None) {
            self.app_event_tx
                .send(AppEvent::RefreshConfigReasoningSummary);
        }
        self.threads.dots.directory = Default::default();
        self.restart_dot_subscription();
        if left_dot {
            self.threads.dots.origin = None;
            self.recheck_dot_login(app_server);
            if let Some(id) = displayed {
                self.app_event_tx
                    .send(AppEvent::Dot(crate::dot::Event::RestoreCodingView(id)));
            }
        } else if self.overview_selected_index().is_some() {
            self.discover_dot_for_agents(app_server);
        }
        if self.agents_overview.workspace.is_open()
            || self.reconnect.presentation == ReconnectPresentation::Overview
        {
            self.refresh_agents_overview_threads(app_server);
        }
        if let Some(owner) = interrupted_overview_owner
            && owner != app_server.backend_id()
            && let Some(handle) = self.backend_registry.request_handle(owner)
        {
            self.start_agents_overview_refresh_for_backend(owner, handle);
        }
        self.chat_widget.forget_inherited_quota_provider();
        self.chat_widget.statusline_disconnected = false;
        self.chat_widget.refresh_status_line();
        self.chat_widget.update_account_state(
            bootstrap.status_account_display,
            bootstrap.plan_type,
            bootstrap.has_chatgpt_account,
            matches!(bootstrap.auth_mode, Some(TelemetryAuthMode::Chatgpt)),
        );
        if self.chat_widget.has_chatgpt_account() {
            crate::security_setup::prefetch(
                &self.config,
                app_server,
                self.app_event_tx.clone(),
                self.chat_widget.security_setup_request_id,
            );
        }
        self.feedback_audience = bootstrap.feedback_audience;
        if unconfirmed_preset {
            self.chat_widget
                .retain_input_after_failed_permission_selection();
            self.chat_widget.add_error_message(
                "The server did not confirm your permission change. Check /permissions before sending.".into(),
            );
        } else if displayed.is_some_and(|id| !self.thread_unavailable(id)) {
            self.chat_widget.maybe_send_next_queued_input();
        }
        let connected_notice_key = crate::status::remote_connection::server_version_notice_key(
            &self.app_server_target,
            app_server.server_codex_home(),
            client_version,
            app_server.server_version(),
        );
        if !self.local_settings.tui.show_server_version_notice
            || self.reconnect.seen_version_notice != connected_notice_key
        {
            self.reconnect.seen_version_notice = None;
            self.update_server_version_overview_notice(
                client_version,
                /*server_version*/ None,
            );
        }
        if let Some((notice, key)) = crate::status::remote_connection::pending_server_version_notice(
            &self.local_settings.tui,
            &self.app_server_target,
            self.config.features.enabled(Feature::DaemonUpdates),
            app_server.server_codex_home(),
            client_version,
            app_server.server_version(),
            self.reconnect.seen_version_notice.as_deref(),
        ) {
            self.reconnect.seen_version_notice = Some(key);
            self.update_server_version_overview_notice(client_version, app_server.server_version());
            if self.reconnect.presentation != ReconnectPresentation::Overview {
                self.chat_widget.add_server_version_warning(notice);
            }
        }
        if self.pending_startup_thread_start {
            self.chat_widget
                .set_queue_submissions_until_session_configured(/*queue*/ true);
        }
        if discard_replaced_view_input
            && let Err(err) = tui.discard_pending_input_before_interactive_screen()
        {
            tracing::warn!(%err, "failed to discard input after reconnecting");
        }
        Ok(())
    }
}
