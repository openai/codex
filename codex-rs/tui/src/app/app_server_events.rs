//! App-server event stream handling for the TUI app.
//! Hidden structured threads reject requests instead of entering interactive routing.

use super::App;
use super::ThreadBufferedEvent;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use super::app_server_event_targets::server_request_thread_id;
use super::app_server_requests::BufferedServerRequest;
use super::app_server_requests::ResolvedAppServerRequest;
use super::dynamic_tool_tasks::DeferredTool;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event::RateLimitRefreshOrigin;
use crate::app_event::RateLimitSource;
#[cfg(any(target_os = "windows", test))]
use crate::app_event::WindowsSandboxEnableMode;
use crate::app_info::app_info_from_api;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::status_account_display_from_auth_mode;
use crate::chatwidget::PendingCloudStatus;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::AccountUpdateReason;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::RateLimitReachedType;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadSource;
use codex_app_server_protocol::ThreadStatus;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

impl App {
    pub(super) fn refresh_connector_directories(
        &mut self,
        owner: crate::backend_id::BackendId,
        notification: &codex_app_server_protocol::AppListUpdatedNotification,
    ) {
        let apps = notification.data.iter().cloned();
        let connectors = apps.map(app_info_from_api).collect::<Vec<_>>();
        for (key, widget) in self.displayed_backend_editors(owner) {
            if key.is_some_and(|key| key.backend_id == owner) {
                widget.refresh_connector_directory_after_notification(&connectors);
            }
        }
    }

    async fn reject_unsupported_app_server_request(
        &mut self,
        unsupported: super::app_server_requests::UnsupportedAppServerRequest,
        request: &BufferedServerRequest,
        owner: crate::backend_id::BackendId,
    ) {
        tracing::warn!(
            request_id = ?unsupported.request_id,
            message = unsupported.message,
            "rejecting unsupported app-server request"
        );
        if self.selected_backend_id() == owner {
            self.chat_widget
                .add_error_message(unsupported.message.clone());
        }
        let result = request
            .reply
            .clone()
            .reject(JSONRPCErrorError {
                code: -32000,
                message: unsupported.message,
                data: None,
            })
            .await
            .map_err(|err| format!("failed to reject app-server request: {err}"));
        if let Err(err) = result {
            tracing::warn!("{err}");
        }
    }

    pub(super) async fn drain_ready_cloud_events(&mut self, server: &mut AppServerSession) {
        use futures::FutureExt as _;
        while !self.chat_widget.thread_stream_disconnected
            && let Some(Some(event)) =
                tokio::task::unconstrained(server.next_event()).now_or_never()
        {
            self.handle_backend_event(server, event).await;
        }
    }

    pub(super) fn ensure_cloud_idle_check(&mut self, server: &AppServerSession, id: ThreadId) {
        if !matches!(
            self.chat_widget.pending_cloud_status,
            Some(PendingCloudStatus::CheckingIdle(..))
        ) && let Some(turn) = self.chat_widget.restored_running_turn_id()
        {
            self.start_cloud_idle_check(
                server.backend_id(),
                server.request_handle(),
                id,
                turn.to_owned(),
            );
        }
    }

    pub(super) fn start_cloud_idle_check(
        &mut self,
        owner: crate::backend_id::BackendId,
        handle: AppServerRequestHandle,
        id: ThreadId,
        turn: String,
    ) {
        if let AppServerRequestHandle::Cloud(handle) = handle {
            let probe =
                super::resume_preparation::confirm_cloud_idle(owner, handle, id, turn.clone());
            self.chat_widget.pending_cloud_status = Some(PendingCloudStatus::CheckingIdle(
                turn,
                AbortOnDropHandle::new(tokio::spawn(probe)),
            ));
        }
    }

    pub(super) async fn finish_cloud_idle_check(
        &mut self,
        server: &mut AppServerSession,
        result: Option<crate::chatwidget::CloudIdleCheck>,
    ) {
        // A real loss or replacement invalidates the probe. Newer turns on
        // this attachment can still be missing the probed turn's final reply.
        self.drain_ready_cloud_events(server).await;
        self.drain_outgoing_thread_events(/*reattached*/ None).await;
        if !matches!(
            self.chat_widget.pending_cloud_status,
            Some(PendingCloudStatus::CheckingIdle(..))
        ) {
            return;
        }
        self.chat_widget.pending_cloud_status = None;
        if let Some((owner, id, turn, result)) = result
            && server.backend_id() == owner
            && self.current_displayed_thread_id() == Some(id)
            && self.chat_widget.thread_id() == Some(id)
            && !self.chat_widget.thread_stream_disconnected
        {
            match result {
                Ok(refresh) => {
                    // Hold input through the worker's ordered recovery: the header
                    // is terminal, but the final reply has not been loaded yet.
                    if refresh.send(()).is_ok() {
                        self.chat_widget.hold_cloud_input();
                        self.ensure_thread_channel(id).confirmed_cloud_turn = Some(turn);
                    }
                }
                Err(error) => {
                    self.chat_widget.hold_cloud_input();
                    self.ensure_thread_channel(id).mark_replay_only();
                    self.chat_widget.pause_unavailable_thread();
                    self.chat_widget.pending_cloud_status =
                        Some(PendingCloudStatus::RecoveryFailed);
                    self.chat_widget.add_error_message(error.to_string());
                }
            }
        }
    }

    pub(super) async fn handle_app_server_event(
        &mut self,
        app_server_client: &AppServerSession,
        event: AppServerEvent,
    ) {
        let owner = app_server_client.backend_id();
        if self.observe_rename(owner, &event).await {
            return;
        }
        self.observe_parked_root_event(owner, &event).await;
        match event {
            AppServerEvent::CloudInventoryChanged(lifecycle) => {
                self.invalidate_cloud_inventory(app_server_client, lifecycle.as_deref());
                if let Some(ServerNotification::ThreadStatusChanged(status)) = lifecycle.as_deref()
                    && let Ok(id) = ThreadId::from_string(&status.thread_id)
                    && self.chat_widget.thread_id() == Some(id)
                    && self.current_displayed_thread_id() == Some(id)
                    && self
                        .threads
                        .thread_event_channels
                        .get(&id)
                        .is_some_and(|c| {
                            c.recovered_cloud_history
                                && c.backend_id
                                    .or_else(|| self.backend_registry.owner(id))
                                    .is_none_or(|owner| owner == app_server_client.backend_id())
                        })
                    && (matches!(status.status, ThreadStatus::Idle)
                        || (self.chat_widget.thread_stream_disconnected
                            && matches!(status.status, ThreadStatus::Active { .. })))
                {
                    self.drain_outgoing_thread_events(/*reattached*/ None).await;
                    if self.chat_widget.restored_running_turn_id().is_none() {
                        self.chat_widget
                            .set_awaiting_cloud_turn(status.status != ThreadStatus::Idle);
                        if self.active_turn_id_for_thread(id).await.is_none() {
                            self.chat_widget.maybe_send_next_queued_input();
                        }
                    }
                }
            }
            AppServerEvent::Lagged { skipped } => {
                tracing::warn!(
                    skipped,
                    "app-server event consumer lagged; dropping ignored events"
                );
                self.chat_widget.finish_mcp_startup_after_lag();
                let owner = app_server_client.backend_id();
                self.note_backend_stream_gap(owner);
                if owner == self.selected_backend_id() {
                    self.chat_widget.request_redraw();
                }
                self.cancel_agents_overview_refresh(owner);
                self.reset_agents_overview_discovery(owner);
                let registry = &self.backend_registry;
                let belongs_to_other =
                    |id: &ThreadId| registry.owner(*id).is_some_and(|known| known != owner);
                self.threads
                    .overview
                    .refresh_notifications
                    .retain(|id, _| belongs_to_other(id));
                self.threads
                    .overview
                    .activity
                    .retain(|id, _| belongs_to_other(id));
                self.threads
                    .overview
                    .last_messages
                    .retain(|id, _| belongs_to_other(id));
                self.threads
                    .overview
                    .usage
                    .retain(|id, _| belongs_to_other(id));
                self.agents_overview.pending_usage = None;
                self.agents_overview.usage_disabled = false;
                self.repaint_agents_overview();
                self.refresh_agents_overview_threads(app_server_client);
                if let Some(root_thread_id) = self.root_thread_id()
                    && !self.agents_mut().queue_picker_refresh(root_thread_id)
                {
                    self.refresh_agent_picker_threads(app_server_client, root_thread_id);
                }
            }
            AppServerEvent::ServerNotification(notification) => {
                if let ServerNotificationThreadTarget::Thread(thread_id) =
                    server_notification_thread_target(notification.as_ref())
                    && !self
                        .backend_registry
                        .observe(app_server_client.backend_id(), thread_id)
                {
                    return;
                }
                let request_resolved = matches!(
                    notification.as_ref(),
                    ServerNotification::ServerRequestResolved(_)
                );
                self.handle_server_notification_event(app_server_client, *notification)
                    .await;
                if request_resolved {
                    self.repaint_agents_overview();
                }
            }
            AppServerEvent::ServerRequest(request) => {
                let request =
                    BufferedServerRequest::new(*request, &app_server_client.request_handle());
                self.handle_server_request_event(
                    app_server_client,
                    request,
                    /*source_config*/ None,
                )
                .await;
                self.repaint_agents_overview();
            }
            AppServerEvent::ThreadStreamReconnected(thread_id) => {
                if let Ok(id) = ThreadId::from_string(&thread_id)
                    && self.current_displayed_thread_id() == Some(id)
                    && self.chat_widget.thread_id() == Some(id)
                    && self.chat_widget.thread_stream_disconnected
                    && self.reconnect.cloud_resume.is_none()
                    && let Some(channel) = self.threads.thread_event_channels.get_mut(&id)
                    && channel
                        .backend_id
                        .is_none_or(|owner| owner == app_server_client.backend_id())
                {
                    if !channel.recovered_cloud_history
                        && self
                            .thread_views
                            .current()
                            .chat_widget
                            .needs_question_answer_history()
                    {
                        return;
                    }
                    if channel.recovered_cloud_history {
                        channel.history_may_be_incomplete = false;
                    } else {
                        channel.mark_history_gap();
                    }
                    let store = channel.store.clone();
                    self.drain_outgoing_thread_events(/*reattached*/ None).await;
                    self.chat_widget.review_recovered_question_answers();
                    self.chat_widget.thread_stream_disconnected = false;
                    self.ensure_cloud_idle_check(app_server_client, id);
                    let store = store.lock().await;
                    self.chat_widget.finish_cloud_handoff(
                        store.active_turn_id(),
                        store.latest_turn_id.as_deref(),
                    );
                }
            }
            AppServerEvent::ThreadStreamDisconnected(mut error) => {
                let Ok(id) = ThreadId::from_string(&error.thread_id) else {
                    return;
                };
                let AppServerRequestHandle::Cloud(_) = app_server_client.request_handle() else {
                    return;
                };
                let owner = app_server_client.backend_id();
                if self.pending_startup_thread_start && self.task_root.is_none() {
                    self.reconnect
                        .startup_cloud_losses
                        .insert((owner, id), error);
                    return;
                }
                let Some(channel) = self.threads.thread_event_channels.get(&id) else {
                    return;
                };
                let bound = channel
                    .backend_id
                    .or_else(|| self.backend_registry.owner(id));
                if self.current_displayed_thread_id() == Some(id)
                    && self.chat_widget.thread_id() == Some(id)
                    && bound.is_none_or(|b| b == owner)
                {
                    self.chat_widget.hold_cloud_input();
                    self.drain_outgoing_thread_events(/*reattached*/ None).await;
                    if error.will_retry {
                        if !error.turn_id.is_empty() {
                            self.chat_widget.intercepted_cloud_completion =
                                Some((error.turn_id.clone(), None));
                            self.ensure_thread_channel(id).confirmed_cloud_turn =
                                Some(error.turn_id);
                        }
                        self.start_cloud_resume(app_server_client);
                    } else {
                        self.ensure_thread_channel(id).mark_replay_only();
                        self.chat_widget.pause_unavailable_thread();
                        self.chat_widget.add_error_message(error.error.message);
                    }
                    return;
                }
                if self.current_displayed_thread_id() == Some(id) || bound != Some(owner) {
                    return;
                }
                error.will_retry = false;
                self.handle_server_notification_event(
                    app_server_client,
                    ServerNotification::Error(*error),
                )
                .await;
            }
            AppServerEvent::Disconnected { message } => {
                // The request result distinguishes a refused start from a lost reply.
                if self.pending_startup_thread_start
                    && !matches!(self.app_server_target, crate::AppServerTarget::Embedded)
                {
                    return;
                }
                if self.begin_reconnect() {
                    return;
                }
                tracing::warn!("app-server event stream disconnected: {message}");
                self.chat_widget.add_error_message(message.clone());
                self.app_event_tx.send(AppEvent::FatalExitRequest(message));
            }
        }
    }

    async fn handle_server_notification_event(
        &mut self,
        app_server_client: &AppServerSession,
        mut notification: ServerNotification,
    ) {
        if let ServerNotification::FsChanged(change) = &notification
            && let Ok(request) = uuid::Uuid::parse_str(&change.watch_id)
        {
            for doc in self
                .threads
                .sidebars
                .values()
                .flat_map(|pane| pane.documents.values())
            {
                if doc.backend == app_server_client.backend_id()
                    && let Some((token, refresh)) = &doc.watch
                    && *token == request
                    && change.changed_paths.iter().any(|path| {
                        doc.path
                            .starts_with(&codex_utils_path_uri::PathUri::from_abs_path(path))
                    })
                {
                    refresh.send_replace(());
                    break;
                }
            }
        }
        if let ServerNotification::TurnModerationMetadata(metadata) = &mut notification
            && (!super::safety_recourse::supports_server(app_server_client)
                || self
                    .root_thread_id()
                    .is_none_or(|id| id.to_string() != metadata.thread_id))
            && let Some(metadata) = metadata.metadata.as_object_mut()
        {
            metadata.remove("safety_block");
            metadata.remove("safety_recourse");
        }
        // A picker can leave an old runtime's close notification queued while the same thread
        // is resumed. Thread IDs survive reloads, so confirm that the displayed thread is still
        // unloaded before routing a close that would exit the TUI or switch away from it.
        if let ServerNotification::ThreadClosed(closed) = &notification
            && let Ok(thread_id) = ThreadId::from_string(&closed.thread_id)
            && self.current_displayed_thread_id() == Some(thread_id)
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(/*secs*/ 5);
            for attempt in 0..2 {
                let result = tokio::time::timeout_at(
                    deadline,
                    app_server_client
                        .request_handle()
                        .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
                            request_id: RequestId::String(format!(
                                "thread-closed-{thread_id}-{attempt}"
                            )),
                            params: ThreadReadParams {
                                thread_id: closed.thread_id.clone(),
                                include_turns: false,
                            },
                        }),
                )
                .await;
                match result {
                    Ok(Ok(response))
                        if !matches!(response.thread.status, ThreadStatus::NotLoaded) =>
                    {
                        return;
                    }
                    Ok(Ok(_)) => break,
                    // Unpersisted closed threads can no longer be read. Preserve that close
                    // and compatibility with servers that do not support this request.
                    Ok(Err(TypedRequestError::Server { source, .. }))
                        if matches!(source.code, -32602..=-32600) =>
                    {
                        break;
                    }
                    Ok(Err(TypedRequestError::Server { source, .. }))
                        if source.code == -32603 && attempt == 0 =>
                    {
                        continue;
                    }
                    Ok(Err(_)) | Err(_) => {
                        // A failed read does not confirm closure. Remote connections recover
                        // through the normal reconnect path, rather than exiting the TUI.
                        tracing::warn!("could not confirm displayed thread closure");
                        if self.begin_reconnect() {
                            return;
                        }
                        break;
                    }
                }
            }
        }

        let target = server_notification_thread_target(&notification);
        // Capture delivery before discovery can promote the parked subscription.
        let delivered = if let ServerNotificationThreadTarget::Thread(id) = target {
            let key = app_server_client.backend_id().thread(id);
            self.threads
                .parked_stores
                .get(&key)
                .is_some_and(|parked| self.thread_views.owns_parked_view(key, &parked.store))
                || (self.agents_overview.cloud_rows.preparing(key)
                    && !self.threads.thread_event_channels.contains_key(&id))
                || (self.thread_views.current_key() == Some(key)
                    && self.chat_widget.cloud_connection_pending()
                    && self.active_thread_id().is_none())
        } else {
            false
        };
        self.observe_sidebar_agent_event(&notification);
        if let ServerNotification::ThreadStatusChanged(status) = &notification {
            let _ = self.dynamic_tool_status_updates.send(status.clone());
        }

        if let ServerNotification::ThreadStarted(started) = &notification
            && started.thread.ephemeral
            && matches!(
                started.thread.thread_source.as_ref(),
                Some(ThreadSource::Feature(feature)) if matches!(feature.as_str(), "system" | "thread_title")
            )
        {
            return;
        }
        // Hidden helper threads must not enter visible thread routing or overview refreshes.
        if let ServerNotificationThreadTarget::Thread(thread_id) = target
            && let Some((_, sender)) = self.threads.temporary_structured_requests.get(&thread_id)
        {
            if matches!(
                &notification,
                ServerNotification::ItemCompleted(_) | ServerNotification::TurnCompleted(_)
            ) && sender.send(notification).is_err()
            {
                self.threads
                    .temporary_structured_requests
                    .remove(&thread_id);
            }

            return;
        }
        self.cancel_stale_tools(app_server_client.backend_id(), &notification);
        self.handle_agent_picker_visibility_notification(app_server_client, &notification);
        if let ServerNotificationThreadTarget::Thread(id) = target {
            self.observe_side_chat_notification(
                app_server_client,
                &notification,
                id,
                /*displayed*/ true,
            );
        }

        if let ServerNotification::ThreadStarted(started) = &notification
            && let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) = &started.thread.source
            && self
                .threads
                .overview
                .dispatched_requests
                .contains_key(parent_thread_id)
            && let Ok(thread_id) = codex_protocol::ThreadId::from_string(&started.thread.id)
            && !self.shares_parked_child(self.thread_view_key(*parent_thread_id), thread_id)
        {
            self.threads
                .overview
                .dispatched_requests
                .entry(thread_id)
                .or_default();
        }
        let refresh_overview = self.track_agents_overview_notification(&notification);
        if let ServerNotification::ThreadSettingsUpdated(settings) = &notification
            && let Ok(thread_id) = ThreadId::from_string(&settings.thread_id)
        {
            let key = app_server_client.backend_id().thread(thread_id);
            // Observe at receipt. Replaying queued settings may paint an older cwd.
            if let Some(channel) = self.threads.thread_event_channels.get_mut(&thread_id) {
                channel.observe_live_workspace(key.backend_id, &settings.thread_settings);
            }
            self.update_retained_blank_settings(key, settings).await;
        }
        if refresh_overview
            || matches!(
                &notification,
                ServerNotification::ThreadStarted(_)
                    | ServerNotification::ThreadStatusChanged(_)
                    | ServerNotification::ThreadSettingsUpdated(_)
                    | ServerNotification::ThreadNameUpdated(_)
                    | ServerNotification::ThreadArchived(_)
                    | ServerNotification::ThreadUnarchived(_)
                    | ServerNotification::ThreadDeleted(_)
                    | ServerNotification::ThreadClosed(_)
            )
        {
            self.repaint_agents_overview();
            self.refresh_changed_agents_overview_threads(app_server_client);
        }
        match &notification {
            ServerNotification::ServerRequestResolved(notification) => {
                let notification_thread_id =
                    codex_protocol::ThreadId::from_string(&notification.thread_id).ok();
                self.startup_events.retain(|event| {
                    !matches!(event, ThreadBufferedEvent::Request(request)
                        if request.id() == &notification.request_id
                            && server_request_thread_id(request) == notification_thread_id)
                });
                if let Some(thread_id) = notification_thread_id
                    && let Some(requests) = self
                        .threads
                        .overview
                        .dispatched_requests
                        .get_mut(&thread_id)
                {
                    requests.retain(|request| request.request.id() != &notification.request_id);
                }
                if let Some(resolved) = self
                    .threads
                    .pending_app_server_requests
                    .resolve_notification(&notification.thread_id, &notification.request_id)
                    // A parent can display a subagent's permission or sign-in prompt.
                    // These views also check the owning thread before dismissing.
                    && (matches!(resolved.request, ResolvedAppServerRequest::PermissionsApproval { .. } | ResolvedAppServerRequest::AppSignIn { .. })
                        || self.chat_widget.thread_id().map(|id| id.to_string()) == Some(resolved.thread_id))
                {
                    self.chat_widget
                        .dismiss_app_server_request(&resolved.request);
                    if self.startup_pending_protected_request {
                        self.startup_pending_protected_request =
                            self.chat_widget.has_active_modal()
                                || self.chat_widget.has_pending_protected_request();
                    }
                }
            }
            ServerNotification::McpServerOauthLoginCompleted(notification) => {
                // The start response identifies the new attempt. Hold completions until then
                // so a replacement's cancellation cannot appear as a fresh login failure.
                if let Some(pending) = self.pending_mcp_login_start.as_mut()
                    && pending.name == notification.name
                {
                    pending.completions.push(notification.clone());
                    return;
                }
                if let Some(login_id) = &notification.login_id
                    && self.active_mcp_login_ids.remove(login_id).is_none()
                {
                    return;
                }
            }

            ServerNotification::AccountRateLimitsUpdated(notification) => {
                let workspace_hard_stop = matches!(
                    notification.rate_limits.rate_limit_reached_type,
                    Some(
                        RateLimitReachedType::WorkspaceOwnerCreditsDepleted
                            | RateLimitReachedType::WorkspaceMemberCreditsDepleted
                            | RateLimitReachedType::WorkspaceOwnerUsageLimitReached
                            | RateLimitReachedType::WorkspaceMemberUsageLimitReached
                    )
                ) || notification.rate_limits.spend_control_reached
                    == Some(true);
                if workspace_hard_stop {
                    self.rate_limit_hard_stop_generation =
                        self.rate_limit_hard_stop_generation.wrapping_add(1);
                }
                self.chat_widget
                    .on_rolling_rate_limit_snapshot(notification.rate_limits.clone());
                if workspace_hard_stop && self.chat_widget.has_chatgpt_account() {
                    // Background inference may publish a hard stop without a foreground Error.
                    self.refresh_rate_limits(app_server_client, RateLimitRefreshOrigin::Recovery);
                }
                return;
            }
            ServerNotification::AccountUpdated(notification) => {
                if !self.reconnect.offline
                    && notification.reason != Some(AccountUpdateReason::WorkspaceRoutingReady)
                {
                    self.recheck_dot_login(app_server_client);
                }
                let owner = app_server_client.backend_id();
                self.cancel_agents_overview_refresh(owner);
                self.reset_agents_overview_discovery(owner);
                self.refresh_changed_agents_overview_threads(app_server_client);
                self.threads.overview.usage.clear();
                self.agents_overview.pending_usage = None;
                self.agents_overview.usage_disabled = false;
                self.repaint_agents_overview();
                if let Some(crate::pager_overlay::Overlay::Analytics(view)) = &mut self.overlay {
                    view.refresh();
                }
                if let Some(view) = &mut self.retained_analytics {
                    view.cancel_loads();
                }
                self.rate_limit_hard_stop_generation =
                    self.rate_limit_hard_stop_generation.wrapping_add(1);
                self.rate_limit_refresh_state.invalidate_recovery();
                let has_codex_backend_auth = matches!(
                    notification.auth_mode,
                    Some(
                        AuthMode::Chatgpt
                            | AuthMode::ChatgptAuthTokens
                            | AuthMode::AgentIdentity
                            | AuthMode::PersonalAccessToken
                    )
                );
                let account_display = status_account_display_from_auth_mode(
                    notification.auth_mode,
                    notification.plan_type,
                );
                let has_chatgpt_account = notification
                    .auth_mode
                    .is_some_and(AuthMode::has_chatgpt_account);
                self.account_email_request_id = None;
                // Only the active provider will be refreshed in the background.
                let selected_catalog = self.chat_widget.model_catalog();
                let retained_provider = selected_catalog.provider().filter(|_| {
                    notification.reason == Some(AccountUpdateReason::WorkspaceRoutingReady)
                        && has_chatgpt_account
                        && self.chat_widget.has_chatgpt_account()
                });
                let selected = self.thread_views.current_key();
                for (key, widget) in self.displayed_backend_editors(owner) {
                    widget.invalidate_security_setup();
                    widget.clear_account_models(retained_provider.filter(|_| key == selected));
                    // The notification describes the connection account. A parked editor
                    // can receive it only if its own provider uses that account.
                    if key == selected
                        || (widget.requires_openai_auth
                            && widget.quota_source() == Some(RateLimitSource::Account))
                    {
                        widget.update_account_state(
                            account_display.clone(),
                            notification.plan_type,
                            has_chatgpt_account,
                            has_codex_backend_auth,
                        );
                        widget.refresh_plugin_mentions();
                    } else {
                        widget.invalidate_account_state();
                        widget.refresh_status_surfaces();
                    }
                }
                self.model_catalog = self.chat_widget.model_catalog();
                // Empty catalogs are already refreshed by update_account_state. Keep
                // the startup models usable while checking for updated choices.
                if retained_provider.is_some()
                    && !self.model_catalog.models().is_empty()
                    && app_server_client.thread_params_mode() != crate::ThreadParamsMode::Cloud
                {
                    self.model_catalog.restore_routing_models();
                    self.chat_widget.refresh_account_scoped_models();
                }
                if self.chat_widget.has_chatgpt_account() {
                    self.refresh_account_email(app_server_client);
                    crate::security_setup::prefetch(
                        &self.config,
                        app_server_client,
                        self.app_event_tx.clone(),
                        self.chat_widget.security_setup_request_id,
                    );
                }
                return;
            }
            ServerNotification::ExternalAgentConfigImportCompleted(notification) => {
                let should_report_completion = app_server_client
                    .consume_external_agent_config_import_completion(&notification.import_id);
                if !app_server_client.uses_remote_workspace()
                    && let Err(err) = self.refresh_in_memory_config_from_disk().await
                {
                    tracing::warn!(
                        error = %err,
                        "failed to refresh config after external agent config import"
                    );
                }
                let cwd = self.chat_widget.config_ref().cwd.to_path_buf();
                self.chat_widget.refresh_plugin_mentions();
                self.chat_widget.submit_op(AppCommand::reload_user_config());
                self.fetch_plugins_list(app_server_client, cwd);
                if should_report_completion {
                    self.chat_widget.add_plain_history_lines(
                        crate::external_agent_config_migration::flow::external_agent_config_migration_finished_lines(notification),
                    );
                }
                return;
            }
            ServerNotification::AppListUpdated(notification) => {
                self.refresh_connector_directories(app_server_client.backend_id(), notification);
                return;
            }
            _ => {}
        }

        match target {
            ServerNotificationThreadTarget::Thread(thread_id) => {
                if self.saved_openings.observe(
                    app_server_client.backend_id(),
                    thread_id,
                    self.threads.thread_event_channels.get(&thread_id),
                    &notification,
                ) {
                    return;
                }
                if self.current_displayed_thread_id() != Some(thread_id)
                    && let ServerNotification::ItemCompleted(item) = &notification
                    && let ThreadItemPayload::UserMessage {
                        client_id: Some(client_id),
                        ..
                    } = &item.item.payload
                {
                    // Acknowledge by ID before routing can discard the receipt. ID-less receipts
                    // cannot safely distinguish identical pending submissions.
                    let mut store = match self.threads.thread_event_channels.get(&thread_id) {
                        Some(channel) => Some(channel.store.lock().await),
                        None => None,
                    };
                    for input in store
                        .as_mut()
                        .and_then(|store| store.input_state.as_mut())
                        .into_iter()
                        .chain(
                            self.threads
                                .input_states
                                .get_mut(&app_server_client.backend_id().thread(thread_id)),
                        )
                    {
                        if app_server_client.thread_params_mode() == crate::ThreadParamsMode::Cloud
                        {
                            input.reconcile_confirmed_messages(std::slice::from_ref(client_id));
                        } else if input
                            .pending_steers
                            .front()
                            .is_some_and(|pending| pending.client_id == *client_id)
                        {
                            input.pending_steers.pop_front();
                        }
                    }
                }
                let background_voice = self.background_voice.as_ref().is_some_and(|owner| {
                    owner.thread_id() == Some(thread_id) && owner.realtime_conversation_is_running()
                });
                if self.task_root.is_none()
                    && !self.pending_startup_thread_start
                    && !background_voice
                {
                    return;
                }
                if delivered {
                    return;
                }
                let untracked_thread =
                    self.task_root.is_some() && !self.owns_thread_for_routing(thread_id);
                if untracked_thread
                    && !self
                        .owns_untracked_notification(app_server_client, thread_id, &notification)
                        .await
                {
                    return;
                }
                if self.task_root.is_none() && !background_voice {
                    self.startup_events
                        .push_back(ThreadBufferedEvent::Notification(Box::new(notification)));
                } else if let Err(err) = self
                    .enqueue_thread_notification(thread_id, notification)
                    .await
                {
                    tracing::warn!("failed to enqueue app-server notification: {err}");
                }
                return;
            }
            ServerNotificationThreadTarget::InvalidThreadId(thread_id) => {
                tracing::warn!(
                    thread_id,
                    "ignoring app-server notification with invalid thread_id"
                );
                return;
            }
            ServerNotificationThreadTarget::AppScoped => {
                tracing::debug!(
                    "ignoring app-scoped MCP startup notification without a TUI app-level target"
                );
                return;
            }
            ServerNotificationThreadTarget::Global => {}
        }

        #[cfg(any(target_os = "windows", test))]
        if let ServerNotification::WindowsSandboxSetupCompleted(result) = notification {
            let Some((mode, preset, profile_selection)) =
                self.windows_sandbox.pending_setup.clone()
            else {
                return;
            };
            let expected_mode = match mode {
                WindowsSandboxEnableMode::Elevated => {
                    codex_app_server_protocol::WindowsSandboxSetupMode::Elevated
                }
                WindowsSandboxEnableMode::Legacy => {
                    codex_app_server_protocol::WindowsSandboxSetupMode::Unelevated
                }
            };
            if result.mode != expected_mode {
                return;
            }
            if result.success {
                self.app_event_tx
                    .send(AppEvent::EnableWindowsSandboxForAgentMode {
                        preset,
                        mode,
                        profile_selection,
                    });
            } else if mode == WindowsSandboxEnableMode::Elevated {
                self.app_event_tx
                    .send(AppEvent::OpenWindowsSandboxFallbackPrompt {
                        preset,
                        profile_selection,
                    });
            } else {
                self.windows_sandbox.pending_setup = None;
                self.chat_widget.clear_windows_sandbox_setup_status();
                self.windows_sandbox.setup_started_at = None;
                if self
                    .chat_widget
                    .recover_inline_permission_profile_selection()
                {
                    self.chat_widget
                        .event_sender()
                        .send(AppEvent::SettingsSelectionClosed);
                } else {
                    self.chat_widget
                        .retain_input_after_failed_permission_selection();
                }
                self.chat_widget.add_error_message(format!(
                    "Windows sandbox setup failed: {}",
                    result.error.unwrap_or_else(|| "unknown error".to_string())
                ));
            }
            return;
        }

        self.chat_widget
            .handle_server_notification(notification, /*replay_kind*/ None);
    }

    pub(in crate::app) async fn handle_server_request_event(
        &mut self,
        app_server_client: &AppServerSession,
        buffered_request: BufferedServerRequest,
        source_config: Option<&crate::legacy_core::config::Config>,
    ) {
        let request = &buffered_request.request;
        let thread_id = server_request_thread_id(request);
        let backend_id = app_server_client.backend_id();
        if thread_id
            .and_then(|id| self.thread_backend_id(id))
            .is_some_and(|owner| owner != backend_id)
        {
            // A shared server may deliver a request owned by another client.
            return;
        }
        if let Some((kind, _)) =
            thread_id.and_then(|id| self.threads.temporary_structured_requests.get(&id))
        {
            // Managed policy can allow a title turn to ask a question. Keep it on
            // the hidden thread until the structured turn times out, as on desktop.
            if *kind == crate::temporary_structured_request::TemporaryThreadKind::Title
                && matches!(request, ServerRequest::ToolRequestUserInput { params, .. } if params.is_blocking)
            {
                return;
            }
            self.reject_unsupported_app_server_request(
                super::app_server_requests::UnsupportedAppServerRequest {
                    request_id: request.id().clone(),
                    message:
                        "temporary structured threads cannot request tools or user interaction"
                            .to_string(),
                },
                &buffered_request,
                app_server_client.backend_id(),
            )
            .await;
            return;
        }
        if let ServerRequest::DynamicToolCall { request_id, params } = &request {
            let tui_tool = params.namespace.as_deref() == Some(crate::dynamic_tools::NAMESPACE);
            // Another client may own this request on a shared server.
            let key = (backend_id, request_id.clone());
            if self.threads.dynamic_tool_tasks.contains_key(&key)
                || (!tui_tool && !app_server_client.uses_embedded_app_server())
            {
                return;
            }

            let requires_mcp = crate::dynamic_tools::DELEGATION_TOOLS
                .contains(&params.tool.as_str())
                || matches!(
                    app_server_client.thread_tool_transport(),
                    crate::dynamic_tools_mcp::ThreadToolTransport::Mcp(_)
                );
            let completion_tx = self.saved_openings.tx.clone();
            if !tui_tool
                || requires_mcp
                || thread_id.is_some_and(|id| self.threads.abandoned_side_threads.contains(&id))
            {
                let response = crate::dynamic_tools::failure_response(if requires_mcp {
                    "TUI task tools require the approval-gated MCP server"
                } else {
                    "TUI dynamic tools require an active task in the TUI namespace"
                });
                let generation = uuid::Uuid::new_v4();
                self.threads.dynamic_tool_tasks.insert(
                    key,
                    super::dynamic_tool_tasks::DynamicToolTask {
                        source: params.thread_id.clone(),
                        deferred: None,
                        generation,
                        reply: buffered_request.reply,
                        task: None,
                    },
                );
                completion_tx.send(AppEvent::DynamicToolCallCompleted {
                    backend_id,
                    generation,
                    request_id: request_id.clone(),
                    response,
                });
                return;
            }
            let app_event_tx = self.backend_completion_sender(backend_id);
            let config = source_config.unwrap_or(&self.config);
            let generation = uuid::Uuid::new_v4();
            let request_handle = app_server_client.request_handle();
            let status_updates = self.dynamic_tool_status_updates.subscribe();
            let request_id = request_id.clone();
            let task_request_id = request_id.clone();
            let source_thread_id = params.thread_id.clone();
            let inherits_task_tools = params.tool == "fork_thread"
                && params
                    .arguments
                    .get("threadId")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|thread_id| ThreadId::from_string(thread_id).ok())
                    .is_none_or(|thread_id| app_server_client.task_tools_available(thread_id));
            let params = params.clone();
            let mut thread_start_params =
                crate::app_server_session::thread_start_params_from_config(
                    crate::app_server_session::LaunchOverrides::for_session(
                        config,
                        app_server_client.thread_params_mode(),
                    ),
                    config,
                    app_server_client.thread_params_mode(),
                    app_server_client.remote_cwd_override(),
                    /*session_start_source*/ None,
                );
            app_server_client
                .thread_tool_transport()
                .configure(&mut thread_start_params);
            let features = config.features.get().clone();
            let overview = &self.threads.overview;
            let (deferred, ready) = thread_id
                .filter(|id| overview.archive_blocks_work(backend_id.thread(*id)))
                .map(|id| DeferredTool::wait_for_archive(app_server_client, id, &params))
                .unzip();
            let task = tokio::spawn(async move {
                let call = crate::dynamic_tools::execute(
                    request_handle,
                    params,
                    thread_start_params,
                    features,
                    status_updates,
                    Some(&app_event_tx),
                );
                let response = if let Some(wait) = ready
                    && !wait.await
                {
                    crate::dynamic_tools::failure_response("Could not verify a pending tool call")
                } else {
                    call.await
                };
                if inherits_task_tools
                    && response.success
                    && let [
                        codex_app_server_protocol::DynamicToolCallOutputContentItem::InputText {
                            text,
                        },
                    ] = response.content_items.as_slice()
                    && let Ok(result) = serde_json::from_str::<serde_json::Value>(text)
                    && let Some(thread_id) =
                        result.get("threadId").and_then(serde_json::Value::as_str)
                    && let Ok(thread_id) = ThreadId::from_string(thread_id)
                {
                    let event = AppEvent::TaskToolsAvailable {
                        backend_id,
                        thread_id,
                    };
                    app_event_tx.send(event);
                }
                completion_tx.send(AppEvent::DynamicToolCallCompleted {
                    backend_id,
                    generation,
                    request_id,
                    response,
                });
            });
            self.threads.dynamic_tool_tasks.insert(
                (backend_id, task_request_id),
                super::dynamic_tool_tasks::DynamicToolTask {
                    source: source_thread_id,
                    deferred,
                    generation,
                    reply: buffered_request.reply,
                    task: Some(AbortOnDropHandle::new(task)),
                },
            );
            return;
        }

        let background_voice = self.background_voice.as_ref().is_some_and(|owner| {
            owner.realtime_conversation_is_running()
                && owner.thread_id().is_some()
                && owner.thread_id() == thread_id
        });
        if thread_id
            .is_some_and(|thread_id| self.threads.abandoned_side_threads.contains(&thread_id))
        {
            self.reject_unsupported_app_server_request(
                super::app_server_requests::UnsupportedAppServerRequest {
                    request_id: request.id().clone(),
                    message: "side conversation was closed".to_string(),
                },
                &buffered_request,
                app_server_client.backend_id(),
            )
            .await;
            return;
        }
        if thread_id.is_some()
            && self.task_root.is_none()
            && !background_voice
            && self.pending_startup_thread_start
        {
            if let Some(unsupported) = self
                .threads
                .pending_app_server_requests
                .note_buffered_request(&buffered_request)
            {
                self.reject_unsupported_app_server_request(
                    unsupported,
                    &buffered_request,
                    app_server_client.backend_id(),
                )
                .await;
                return;
            }
            self.startup_events
                .push_back(ThreadBufferedEvent::Request(Box::new(
                    buffered_request.request,
                )));
            return;
        }
        let unsupported_request = matches!(
            &request,
            ServerRequest::DynamicToolCall { .. }
                | ServerRequest::AttestationGenerate { .. }
                | ServerRequest::ApplyPatchApproval { .. }
                | ServerRequest::ExecCommandApproval { .. }
        );
        if let ServerRequest::PermissionsRequestApproval { request_id, params } = &request
            && let Err(err) = CoreRequestPermissionProfile::try_from(params.permissions.clone())
        {
            self.reject_unsupported_app_server_request(
                super::app_server_requests::UnsupportedAppServerRequest {
                    request_id: request_id.clone(),
                    message: format!("failed to localize requested filesystem paths: {err}"),
                },
                &buffered_request,
                app_server_client.backend_id(),
            )
            .await;
            return;
        }
        if self
            .threads
            .pending_app_server_requests
            .contains_server_request(request)
        {
            return;
        }
        if let Some(thread_id) = thread_id
            && ((self.root_thread_id() != Some(thread_id)
                && self.active_thread_id() != Some(thread_id))
                || self.chat_widget.cloud_connection_pending())
            && !unsupported_request
            && !background_voice
            && let Some(requests) = self
                .threads
                .overview
                .dispatched_requests
                .get_mut(&thread_id)
        {
            requests.push(buffered_request);
            return;
        }
        if thread_id.is_some()
            && self.task_root.is_none()
            && !background_voice
            && !self.pending_startup_thread_start
            && !unsupported_request
        {
            return;
        }
        if let Some(thread_id) = thread_id
            && self.task_root.is_some()
            && self.root_thread_id() != Some(thread_id)
            && !self.threads.thread_event_channels.contains_key(&thread_id)
            && self.agents().get(&thread_id).is_none()
            && !self.threads.side_threads.contains_key(&thread_id)
            && !unsupported_request
        {
            let thread = app_server_client
                .request_handle()
                .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
                    request_id: RequestId::String(format!("subagent-approval-{thread_id}")),
                    params: ThreadReadParams {
                        thread_id: thread_id.to_string(),
                        include_turns: false,
                    },
                })
                .await;
            let Ok(ThreadReadResponse { thread, .. }) = thread else {
                return;
            };
            if let Some(requests) =
                self.observe_parked_subagent(backend_id.thread(thread_id), &thread)
            {
                requests.push(buffered_request);
                return;
            }
            let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) = thread.source
            else {
                return;
            };
            if self
                .thread_backend_id(parent_thread_id)
                .is_some_and(|owner| owner != backend_id)
            {
                return;
            }
            if !self.owns_thread_for_routing(parent_thread_id) {
                if self
                    .threads
                    .overview
                    .dispatched_requests
                    .contains_key(&parent_thread_id)
                {
                    self.threads
                        .overview
                        .dispatched_requests
                        .entry(thread_id)
                        .or_default()
                        .push(buffered_request);
                }
                return;
            }
        }

        let unsupported = self
            .threads
            .pending_app_server_requests
            .note_buffered_request(&buffered_request);
        if let Some(unsupported) = unsupported {
            self.reject_unsupported_app_server_request(
                unsupported,
                &buffered_request,
                app_server_client.backend_id(),
            )
            .await;
            return;
        }

        let Some(thread_id) = thread_id else {
            tracing::warn!("ignoring threadless app-server request");
            return;
        };

        if self.task_root.is_none() && !background_voice {
            self.startup_events
                .push_back(ThreadBufferedEvent::Request(Box::new(
                    buffered_request.request,
                )));
        } else if let Err(err) = self
            .enqueue_thread_request(thread_id, buffered_request.request)
            .await
        {
            tracing::warn!("failed to enqueue app-server request: {err}");
        }
    }
}
