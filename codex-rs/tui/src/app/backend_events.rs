//! Checks incoming event ownership before consulting native-thread caches or UI state.
//! Connection-wide lifecycle and account events may only update the displayed conversation's UI.

use super::App;
use super::agents_overview_pins::OverviewPins;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::AppServerSessionEvent;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItemPayload;

impl App {
    pub(super) fn disconnect_backend(&mut self, owner: BackendId) {
        self.backend_registry.disconnect(owner);
        self.agents_overview
            .pending_pin_change
            .take_if(|(_, id)| *id == owner);
        self.invalidate_side_subscriptions(owner);
        for pane in self.threads.sidebars.values_mut() {
            for doc in pane
                .documents
                .values_mut()
                .filter(|doc| doc.backend == owner)
            {
                doc.path_actions.set_local_file(/*file*/ None);
            }
        }
        let selected = self.thread_views.current_key();
        for (key, view) in self.thread_views.iter_mut() {
            if key != selected && key.is_some_and(|key| key.backend_id == owner) {
                view.retire_subscription();
            }
        }
    }

    fn invalidate_side_subscriptions(&mut self, owner: BackendId) {
        // Owned side channels survive navigation, even if the editor was dropped.
        for (id, channel) in &mut self.threads.thread_event_channels {
            if channel.backend_id == Some(owner) && self.threads.side_threads.contains_key(id) {
                channel.history_may_be_incomplete = true;
                self.thread_views
                    .retire_passive_subscription(owner.thread(*id));
            }
        }
    }

    async fn observe_background_side_notification(
        &mut self,
        key: ThreadKey,
        notification: &ServerNotification,
    ) {
        // Resolutions already reached their originating request ledger.
        if matches!(notification, ServerNotification::ServerRequestResolved(_)) {
            return;
        }
        let Some(channel) = self.threads.side_channel(key) else {
            return;
        };
        channel
            .store
            .lock()
            .await
            .push_notification_ref(notification);
        if matches!(
            notification,
            ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadReverted(_)
                | ServerNotification::ThreadSettingsUpdated(_)
        ) {
            self.note_thread_stream_gap(key);
        }
        if let Some(view) = self.thread_views.get_mut(key) {
            if self.threads.retains_side_view(key, view) {
                self.handle_background_notification(key, notification.clone());
            } else {
                view.retire_subscription();
            }
        }
    }

    pub(super) async fn handle_polled_backend_event(
        &mut self,
        app_server: &AppServerSession,
        event: AppServerSessionEvent,
    ) {
        if event.backend_id == app_server.backend_id()
            && let AppServerEvent::ServerNotification(notification) = &event.event
        {
            let notification = notification.as_ref();
            if let ServerNotification::ExternalAgentConfigImportCompleted(_) = notification {
                self.refresh_parked_plugin_inventory(event.backend_id);
            } else if let ServerNotification::SkillsChanged(_) = notification {
                let selected = self.thread_views.current_key();
                for (key, view) in self.thread_views.iter_mut() {
                    if key != selected && key.is_some_and(|key| key.backend_id == event.backend_id)
                    {
                        view.chat_widget.handle_server_notification(
                            notification.clone(),
                            /*replay_kind*/ None,
                        );
                    }
                }
            }
        }
        if self.selected_backend_id() != event.backend_id {
            if event.backend_id != app_server.backend_id() {
                return;
            }
            if self.observe_rename(event.backend_id, &event.event).await {
                return;
            }
            self.observe_parked_root_event(event.backend_id, &event.event)
                .await;
            if let AppServerEvent::CloudInventoryChanged(lifecycle) = &event.event {
                self.invalidate_cloud_inventory(app_server, lifecycle.as_deref());
                return;
            }
            let notification = match &event.event {
                AppServerEvent::ServerNotification(notification) => Some(notification.as_ref()),
                _ => None,
            };
            if let Some(ServerNotification::ServerRequestResolved(resolved)) = notification
                && let Some(task) = self
                    .threads
                    .dynamic_tool_tasks
                    .remove(&(event.backend_id, resolved.request_id.clone()))
                && let Some(job) = task.task
            {
                job.abort();
            }
            let lifecycle_changed = matches!(
                notification,
                Some(
                    ServerNotification::ThreadArchived(_)
                        | ServerNotification::ThreadDeleted(_)
                        | ServerNotification::ThreadUnarchived(_)
                )
            );
            let inventory_invalidated =
                matches!(notification, Some(ServerNotification::AccountUpdated(_)))
                    || matches!(&event.event, AppServerEvent::Lagged { .. });
            if let Some(ServerNotification::AppListUpdated(update)) = notification {
                self.refresh_connector_directories(event.backend_id, update);
            }
            if inventory_invalidated {
                self.invalidate_side_subscriptions(event.backend_id);
            }
            if lifecycle_changed
                || inventory_invalidated
                || matches!(&event.event, AppServerEvent::Disconnected { .. })
            {
                self.cancel_agents_overview_refresh(event.backend_id);
                self.reset_agents_overview_discovery(event.backend_id);
            }
            let mut startup_restored = false;
            if let Some(notification) = notification
                && let ServerNotificationThreadTarget::Thread(thread_id) =
                    server_notification_thread_target(notification)
            {
                if self.backend_registry.owner(thread_id) == Some(event.backend_id)
                    && let ServerNotification::ServerRequestResolved(resolved) = notification
                {
                    if let Some(requests) = self
                        .threads
                        .overview
                        .dispatched_requests
                        .get_mut(&thread_id)
                    {
                        requests.retain(|request| request.request.id() != &resolved.request_id);
                    }
                    self.threads
                        .pending_app_server_requests
                        .resolve_notification(&resolved.thread_id, &resolved.request_id);
                    if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
                        channel
                            .store
                            .lock()
                            .await
                            .push_notification_ref(notification);
                    }
                    self.repaint_agents_overview();
                }
                if self.backend_registry.owner(thread_id) == Some(event.backend_id)
                    && let Some((_, sender)) =
                        self.threads.temporary_structured_requests.get(&thread_id)
                    && matches!(
                        notification,
                        ServerNotification::ItemCompleted(_) | ServerNotification::TurnCompleted(_)
                    )
                {
                    let _ = sender.send(notification.clone());
                    return;
                }
                let key = event.backend_id.thread(thread_id);
                if self.observe_side_chat_notification(
                    app_server,
                    notification,
                    thread_id,
                    /*displayed*/ false,
                ) {
                    self.threads.input_states.remove(&key);
                }
                self.observe_background_side_notification(
                    event.backend_id.thread(thread_id),
                    notification,
                )
                .await;
                if self.backend_registry.owner(thread_id) == Some(event.backend_id) {
                    if let ServerNotification::ItemCompleted(item) = notification
                        && let ThreadItemPayload::UserMessage {
                            client_id: Some(client_id),
                            ..
                        } = &item.item.payload
                        && let Some(input) = self.threads.input_states.get_mut(&key)
                    {
                        input.reconcile_confirmed_messages(std::slice::from_ref(client_id));
                    }
                    if lifecycle_changed
                        || (matches!(notification, ServerNotification::ThreadNameUpdated(_))
                            && self.agents_overview.cloud_rows.manages(event.backend_id))
                        || (matches!(notification, ServerNotification::TurnStarted(_))
                            && self.agents_overview.cloud_rows.contains(key))
                        || self.threads.overview.is_unused_startup(thread_id)
                        || matches!(
                            notification,
                            ServerNotification::ThreadStatusChanged(_)
                                | ServerNotification::ThreadReadStateChanged(_)
                        )
                    {
                        startup_restored = self.track_agents_overview_notification(notification);
                        self.repaint_agents_overview();
                    }
                    if let ServerNotification::ThreadStatusChanged(status) = notification {
                        let _ = self.dynamic_tool_status_updates.send(status.clone());
                    }
                }
                if let ServerNotification::ThreadSettingsUpdated(settings) = notification
                    && self.backend_registry.owner(thread_id) == Some(event.backend_id)
                {
                    self.invalidate_search_starts(Some(event.backend_id));
                    self.update_retained_blank_settings(key, settings).await;
                }
                if self
                    .background_voice
                    .as_ref()
                    .and_then(|owner| owner.thread_id())
                    == Some(thread_id)
                    && self
                        .backend_registry
                        .owner(thread_id)
                        .is_none_or(|owner| owner == event.backend_id)
                {
                    self.deliver_background_voice_notification(thread_id, notification);
                } else if matches!(
                    notification,
                    ServerNotification::ThreadRealtimeTranscriptDone(_)
                ) && self.backend_registry.owner(thread_id) == Some(event.backend_id)
                    && self
                        .threads
                        .pending_realtime_transcript_replay
                        .contains_key(&thread_id)
                {
                    // A final caption queued before unsubscribe can outlive the call.
                    self.threads
                        .retain_inactive_realtime_transcript(thread_id, notification);
                }
            }
            if lifecycle_changed || startup_restored {
                self.refresh_changed_agents_overview_threads(app_server);
            } else if inventory_invalidated
                && self.overview_selected_index().is_some()
                && let Some(handle) = self.backend_registry.request_handle(event.backend_id)
            {
                self.start_agents_overview_refresh_for_backend(event.backend_id, handle);
            }
            return;
        }
        self.handle_backend_event(app_server, event).await;
    }

    pub(super) fn invalidate_cloud_inventory(
        &mut self,
        app_server: &AppServerSession,
        lifecycle: Option<&ServerNotification>,
    ) {
        // Native release hints are consumed by observe_parked_root_event.
        if app_server.thread_params_mode() != crate::app_server_session::ThreadParamsMode::Cloud
            || matches!(lifecycle, Some(ServerNotification::ThreadClosed(_)))
        {
            return;
        }
        let owner = app_server.backend_id();
        if lifecycle.is_none() {
            self.invalidate_search_starts(Some(owner));
        }
        let status_changed = matches!(lifecycle, Some(ServerNotification::ThreadStatusChanged(_)));
        if let Some(
            notification @ (ServerNotification::ThreadArchived(_)
            | ServerNotification::ThreadUnarchived(_)
            | ServerNotification::ThreadStatusChanged(_)),
        ) = lifecycle
            && let ServerNotificationThreadTarget::Thread(id) =
                server_notification_thread_target(notification)
            && self.backend_registry.observe(owner, id)
        {
            self.track_agents_overview_notification(notification);
            self.repaint_agents_overview();
            if status_changed && matches!(self.threads.overview.threads.get(&id), Some(Some(_))) {
                return;
            }
        }
        if self.agents_overview.cloud_refresh_pending(owner) {
            self.agents_overview.cloud_inventory_dirty.insert(owner);
            return;
        }
        self.agents_overview.cloud_inventory_dirty.remove(&owner);
        self.agents_overview.refresh_recent_backends.insert(owner);
        if self.visible_cloud_inventory_owner() == Some(owner) {
            self.start_agents_overview_refresh_for_backend(owner, app_server.request_handle());
        }
    }

    pub(super) fn visible_cloud_inventory_owner(&self) -> Option<BackendId> {
        let owner = self.backend_registry.connected_cloud_owner()?;
        ((self.selected_backend_id() != owner || !self.reconnect.offline)
            && self.overview_selected_index().is_some())
        .then_some(owner)
    }

    pub(super) fn poll_cloud_inventory(&mut self, app_server: &AppServerSession, attached: bool) {
        let owner = app_server.backend_id();
        if self.agents_overview.active_refresh.is_some()
            || self.visible_cloud_inventory_owner() != Some(owner)
        {
            return;
        }
        let overview = &mut self.agents_overview;
        if !overview.cloud_refresh_pending(owner)
            && !overview.cloud_inventory_dirty.remove(&owner)
            && !overview.refresh_recent_backends.contains(&owner)
            && overview.initialized.contains(&owner)
            && attached
            && !overview
                .pins_by_backend
                .get(&owner)
                .is_some_and(OverviewPins::pin_check_due)
        {
            return;
        }
        overview.refresh_recent_backends.insert(owner);
        self.start_agents_overview_refresh_for_backend(owner, app_server.request_handle());
    }

    pub(super) async fn handle_backend_event(
        &mut self,
        app_server: &AppServerSession,
        event: AppServerSessionEvent,
    ) {
        if event.backend_id != app_server.backend_id() {
            tracing::warn!("ignoring server event from a different backend");
            return;
        }
        self.handle_app_server_event(app_server, event.event).await;
    }
}
