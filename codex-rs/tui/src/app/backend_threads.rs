//! Retained state for TUI conversations.
use super::task_agents::TaskAgents;
use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use codex_app_server_client::AppServerEvent;

impl App {
    pub(super) fn capture_agents_for_navigation(&mut self, root: ThreadKey) {
        if self.voice_owner_thread_id().is_some() {
            return;
        }
        for (id, _) in self.threads.agents.get(Some(root)).visible_threads() {
            let key = root.backend_id.thread(id);
            if key != root
                && !self.threads.side_threads.contains_key(&id)
                && !self.threads.pending_server_profiles.contains_key(&id)
                && self.check_thread_owner(key).is_ok()
                && self.can_park_view(id)
                && let Some(view) = self.thread_views.get_mut(key)
            {
                view.task_root = Some(root);
                view.parked = Some(ParkedView::Agent);
                // Hand off the subscription even if the agent finished before we left.
                self.threads
                    .overview
                    .dispatched_requests
                    .entry(id)
                    .or_default();
            }
        }
    }

    /// Return the original subscription to normal agent routing before replaying approvals.
    pub(super) fn restore_parked_agents(&mut self, root: ThreadKey) {
        if self.task_root != Some(root) {
            return;
        }
        for (id, entry) in self.threads.agents.get(Some(root)).visible_threads() {
            let key = root.backend_id.thread(id);
            if !entry.is_closed
                && !self.threads.thread_event_channels.contains_key(&id)
                && self.check_thread_owner(key).is_ok()
                && let Some(view) = self.thread_views.get_mut(key)
                && matches!(view.parked, Some(ParkedView::Agent))
                && view.task_root == Some(root)
                && let Some(parked) = self.threads.parked_stores.get(&key)
                && view.receives_from(&parked.store)
            {
                let mut channel = ThreadEventChannel::with_store(Arc::clone(&parked.store));
                channel.backend_id = Some(key.backend_id);
                self.threads.parked_stores.remove(&key);
                self.threads.thread_event_channels.insert(id, channel);
                view.parked = None;
            }
        }
    }

    /// The native worker can see a turn start while the TUI awaits the destination.
    /// Keep the source store alongside that stream until its queued events arrive.
    pub(super) async fn unsubscribe_idle_thread(
        &mut self,
        session: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<bool> {
        if let AppServerRequestHandle::Cloud(handle) = session.request_handle() {
            if let Some(pending) = handle.unsubscribe_if_idle(thread_id.to_string()).await? {
                if self
                    .backend_registry
                    .observe(session.backend_id(), thread_id)
                {
                    let key = session.backend_id().thread(thread_id);
                    let store = self
                        .threads
                        .thread_event_channels
                        .get(&thread_id)
                        .map(|channel| &channel.store)
                        .or_else(|| {
                            self.threads
                                .parked_stores
                                .get(&key)
                                .map(|parked| &parked.store)
                        });
                    if let Some(store) = store {
                        let mut store = store.lock().await;
                        store.pending_cloud_turn = Some(pending);
                        store.poll_cloud_turn();
                    }
                    self.threads
                        .overview
                        .dispatched_requests
                        .entry(thread_id)
                        .or_default();
                }
                return Ok(false);
            }
        } else {
            session.thread_unsubscribe(thread_id).await?;
        }
        self.forget_parked_root(session.backend_id().thread(thread_id));
        Ok(true)
    }

    pub(super) async fn detach_idle_threads_for_navigation(
        &mut self,
        session: &mut AppServerSession,
        destination: ThreadKey,
    ) {
        let owner = session.backend_id();
        let local_destination = (owner == destination.backend_id).then_some(destination.thread_id);
        for (id, channel) in &self.threads.thread_event_channels {
            if Some(*id) == local_destination
                || self.threads.side_threads.contains_key(id)
                || self.saved_openings.preparing(*id, Some(channel))
                || channel.backend_id.is_some_and(|backend| backend != owner)
            {
                continue;
            }
            let store = channel.store.lock().await;
            if store.active_turn_id().is_none() && store.pending_replay_requests().is_empty() {
                continue;
            }
            if !self.backend_registry.observe(owner, *id) {
                continue;
            }
            self.threads
                .overview
                .dispatched_requests
                .entry(*id)
                .or_default();
        }
        self.release_idle_threads(session, destination, /*detach_current*/ true)
            .await;
    }

    pub(super) async fn release_idle_threads(
        &mut self,
        session: &mut AppServerSession,
        destination: ThreadKey,
        detach_current: bool,
    ) {
        if detach_current {
            self.detach_current_thread_for_navigation(session, Some(destination))
                .await;
        }
        let owner = session.backend_id();

        // Parked agents need their root's acknowledgment. Defer this sweep to ordinary navigation.
        if self.agents_overview.cloud_rows.switching.strong_count() > 0 {
            return;
        }
        // Keep the newest idle root and its agents warm. Never evict active work.
        let mut idle = Vec::new();
        let mut agents = Vec::new();
        let has_requests = |id| {
            self.threads
                .overview
                .dispatched_requests
                .get(&id)
                .is_some_and(|requests| !requests.is_empty())
        };
        for (&key, parked) in &self.threads.parked_stores {
            if key == destination
                || self.agents_overview.cloud_rows.contains(key)
                || key.backend_id != owner
                || self.thread_views.current_key() == Some(key)
                || self
                    .threads
                    .thread_event_channels
                    .contains_key(&key.thread_id)
                || has_requests(key.thread_id)
                || self.side_pair_key(key.thread_id).is_some()
                || self
                    .threads
                    .overview
                    .blank_sessions
                    .contains_key(&key.thread_id)
            {
                continue;
            }
            let view = self.thread_views.get(key);
            if let Some(view) = view
                && (!view.receives_from(&parked.store)
                    || !view.can_park()
                    || !view.focus_updates.is_empty()
                    || view.chat_widget.has_unsent_input()
                    || view.chat_widget.is_user_turn_pending_or_running())
            {
                continue;
            }
            let mut store = parked.store.lock().await;
            if store.has_parked_turn() || !store.pending_replay_requests().is_empty() {
                continue;
            }
            let live = view.and_then(|v| v.parked.as_ref());
            let Some(root) = parked.invalidated.or_else(|| view?.task_root) else {
                continue;
            };
            if root != key {
                agents.push((key, Some(root)));
                continue;
            }
            let parked_at = match live {
                Some(ParkedView::Root(root)) => Some(root.parked_at),
                _ if parked.invalidated.is_some() => None,
                _ => continue,
            };
            let navigation = self.threads.agents.get(Some(key));
            if parked_at.is_some() && navigation.pending_approval_threads().next().is_some() {
                continue;
            }
            // The store tracks the root's turn. Navigation tracks its children.
            if !navigation
                .ordered_threads()
                .into_iter()
                .any(|(id, entry)| id != key.thread_id && (entry.is_running || has_requests(id)))
            {
                idle.push((parked_at, key));
            }
        }
        idle.sort_unstable_by_key(|(parked_at, _)| *parked_at);
        // Only a reusable widget can occupy the warm slot.
        if matches!(idle.last(), Some((Some(_), _))) {
            idle.pop();
        }
        // Release agents after their root. A failed unsubscribe or a turn admitted
        // during handoff leaves the original subscription in the map for the next sweep.
        for (key, parent) in idle.into_iter().map(|(_, key)| (key, None)).chain(agents) {
            if let Some(root) = parent
                && (root == destination
                    || self.task_root == Some(root)
                    || self.threads.parked_stores.contains_key(&root))
            {
                continue;
            }
            match self.unsubscribe_idle_thread(session, key.thread_id).await {
                Ok(true) => {
                    self.abort_thread_event_listener(key.thread_id);
                    self.threads
                        .overview
                        .dispatched_requests
                        .remove(&key.thread_id);
                }
                Ok(false) => {}
                Err(err) => tracing::warn!(%err, "failed to unsubscribe idle parked thread"),
            }
        }
    }
}

/// A connector update can discard the editor while the server is still subscribed.
/// Keep its child activity with this exact store until unsubscribe or replacement.
pub(super) struct ParkedSubscription {
    pub(super) store: Arc<Mutex<ThreadEventStore>>,
    pub(super) invalidated: Option<ThreadKey>,
}

impl ParkedSubscription {
    pub(super) fn new(store: Arc<Mutex<ThreadEventStore>>) -> Self {
        Self {
            store,
            invalidated: None,
        }
    }
}

#[derive(Default)]
pub(super) struct BackendThreads {
    pub(super) overview: agents_overview::OverviewThreads,
    pub(super) thread_event_channels: HashMap<ThreadId, ThreadEventChannel>,
    /// Saved composer input for conversations that may need a fresh editor.
    pub(super) input_states: HashMap<ThreadKey, ThreadInputState>,
    /// Subscribed root views and replay buffers for running turns across navigation.
    pub(super) parked_stores: HashMap<ThreadKey, ParkedSubscription>,
    pub(super) thread_event_listener_tasks: HashMap<ThreadId, JoinHandle<()>>,
    pub(super) agents: TaskAgents,
    /// In-flight remote selections; confirmed settings live in each task's server snapshot.
    pub(super) pending_server_profiles: HashMap<ThreadId, PermissionProfileSelection>,
    pub(super) rename_errors: HashMap<ThreadKey, String>,
    pub(super) pending_feedback: HashMap<ThreadKey, Vec<Box<dyn HistoryCell>>>,
    pub(super) renames:
        HashMap<ThreadKey, (super::RenameOrigin, crate::reactive::edits::Edits<String>)>,
    pub(super) side_threads: HashMap<ThreadId, SideThreadState>,
    pub(super) sidebars: HashMap<Option<ThreadId>, sidebar::SidebarPane>,
    pub(super) abandoned_side_threads: HashSet<ThreadId>,
    pub(super) pending_realtime_speech_replay: HashMap<ThreadId, Vec<(String, ThreadItemPayload)>>,
    pub(super) pending_realtime_transcript_replay:
        HashMap<ThreadId, VecDeque<crate::chatwidget::RealtimeTranscriptRecord>>,
    pub(super) realtime_replay_order: VecDeque<ThreadId>,
    pub(super) background_voice_error: Option<(ThreadId, String)>,
    pub(super) temporary_structured_requests: HashMap<
        ThreadId,
        (
            crate::temporary_structured_request::TemporaryThreadKind,
            mpsc::UnboundedSender<ServerNotification>,
        ),
    >,
    pub(super) pending_thread_titles:
        HashMap<(ThreadId, ThreadTitleDestination), CancellationToken>,
    pub(super) pending_app_server_requests: PendingAppServerRequests,
    pub(super) dynamic_tool_tasks: HashMap<
        (
            crate::backend_id::BackendId,
            codex_app_server_protocol::RequestId,
        ),
        dynamic_tool_tasks::DynamicToolTask,
    >,
    pub(super) turn_tips: turn_tips::TurnTips,
    pub(super) dots: dots::State,
}

impl BackendThreads {
    pub(super) fn side_channel(&self, key: ThreadKey) -> Option<&ThreadEventChannel> {
        self.thread_event_channels
            .get(&key.thread_id)
            .filter(|channel| {
                channel.backend_id == Some(key.backend_id)
                    && self.side_threads.contains_key(&key.thread_id)
            })
    }

    pub(super) fn live_side_channel(&self, key: ThreadKey) -> Option<&ThreadEventChannel> {
        self.side_channel(key).filter(|channel| {
            channel.attachment() == ThreadEventAttachment::Live
                && !channel.archived
                && !channel.history_may_be_incomplete
        })
    }

    pub(super) fn retains_side_view(&self, key: ThreadKey, view: &ThreadView) -> bool {
        self.live_side_channel(key)
            .is_some_and(|channel| view.receives_from(&channel.store) && view.can_park())
    }

    /// An outgoing Cloud probe can settle idle without another notification.
    pub(super) async fn prune_parked_stores(&mut self, views: &ThreadViews) {
        let mut idle = Vec::new();
        for (key, parked) in &self.parked_stores {
            if parked.invalidated.is_none()
                && !views.owns_parked_view(*key, &parked.store)
                && !parked.store.lock().await.has_parked_turn()
            {
                idle.push(*key);
            }
        }
        for key in idle {
            self.retire_parked_subscription(key);
        }
    }

    /// Successful handoffs take the original store and keep the tree. All
    /// other releases retire both, including when the editor is already gone.
    pub(super) fn retire_parked_subscription(&mut self, key: ThreadKey) {
        if self.parked_stores.remove(&key).is_some() {
            self.agents.roots.remove(&key);
        }
    }

    pub(super) fn forget_parked_stores(&mut self, owner: BackendId) {
        let keys: Vec<_> = self
            .parked_stores
            .keys()
            .copied()
            .filter(|key| key.backend_id == owner)
            .collect();
        for key in keys {
            self.retire_parked_subscription(key);
        }
    }
}

impl App {
    /// Update durable replay before navigation and live delivery for parked conversations.
    pub(super) async fn observe_parked_root_event(
        &mut self,
        owner: BackendId,
        event: &AppServerEvent,
    ) {
        use super::app_server_event_targets::ServerNotificationThreadTarget;
        use super::app_server_event_targets::server_notification_thread_target;
        self.observe_cloud_row(owner, event);
        if let AppServerEvent::CloudInventoryChanged(Some(event)) = event
            && let ServerNotification::ThreadClosed(closed) = event.as_ref()
            && let Ok(id) = ThreadId::from_string(&closed.thread_id)
            && self.agents_overview.cloud_rows.contains(owner.thread(id))
            && let Some(channel) = self.threads.thread_event_channels.get_mut(&id)
            && channel.backend_id.is_none_or(|backend| backend == owner)
        {
            // A foreground stream may predate its settings snapshot. Once
            // parked it needs a new snapshot before local-only promotion.
            channel.history_may_be_incomplete = true;
        }
        if self.threads.parked_stores.is_empty() {
            return;
        }
        let notification = match event {
            AppServerEvent::ServerNotification(n)
            | AppServerEvent::CloudInventoryChanged(Some(n)) => n.as_ref(),
            AppServerEvent::Lagged { .. } | AppServerEvent::Disconnected { .. } => {
                self.threads.forget_parked_stores(owner);
                self.invalidate_parked_views(owner);
                return;
            }
            AppServerEvent::ThreadStreamDisconnected(error) => {
                if let Ok(id) = ThreadId::from_string(&error.thread_id) {
                    self.forget_parked_root(owner.thread(id));
                }
                return;
            }
            AppServerEvent::ThreadStreamReconnected(id) => {
                if let Ok(id) = ThreadId::from_string(id) {
                    self.forget_parked_root(owner.thread(id));
                }
                return;
            }
            AppServerEvent::CloudInventoryChanged(None) | AppServerEvent::ServerRequest(_) => {
                return;
            }
        };
        let inventory = matches!(event, AppServerEvent::CloudInventoryChanged(_));
        let ServerNotificationThreadTarget::Thread(id) =
            server_notification_thread_target(notification)
        else {
            if !inventory {
                match notification {
                    ServerNotification::AccountUpdated(_)
                    | ServerNotification::AppListUpdated(_) => {
                        self.invalidate_parked_views(owner);
                    }
                    // The displayed backend transfers its quota state at selection.
                    ServerNotification::AccountRateLimitsUpdated(update)
                        if owner != self.selected_backend_id() =>
                    {
                        for (key, view) in self.thread_views.iter_mut() {
                            if key.is_some_and(|key| key.backend_id == owner)
                                && view.parked.is_some()
                            {
                                view.chat_widget
                                    .on_rolling_rate_limit_snapshot(update.rate_limits.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            return;
        };
        let key = owner.thread(id);
        if inventory && matches!(notification, ServerNotification::ThreadClosed(_)) {
            self.forget_parked_root(key);
            return;
        }
        // Inventory rows report agent status; only removals also end a stream.
        let affects_stream = !inventory
            || matches!(
                notification,
                ServerNotification::ThreadArchived(_) | ServerNotification::ThreadDeleted(_)
            );
        let mut live = std::borrow::Cow::Borrowed(notification);
        if affects_stream && let Some(parked) = self.threads.parked_stores.get(&key) {
            let store = parked.store.lock().await;
            if store.replays_discarded_fragment(notification) {
                return;
            }
            if store.preloaded && store.repeats_cloud_history(live.to_mut()) {
                return;
            }
        }
        let notification = live.as_ref();
        let receives = affects_stream
            && self
                .threads
                .observe_parked_notification(key, notification, &self.thread_views)
                .await;
        if affects_stream && let ServerNotification::ThreadStarted(started) = notification {
            self.observe_parked_subagent(key, &started.thread);
        } else if affects_stream
            && let Some(activity) =
                sub_agent_activity_item(notification).and_then(sub_agent_activity_display)
        {
            let id = activity.thread_id;
            self.update_parked_child(key, id, /*confirmed*/ false, |navigation, _| {
                navigation.record_sub_agent_activity(activity.clone());
            });
        } else if affects_stream && let ServerNotification::ItemCompleted(item) = notification {
            self.observe_parked_spawn(key, &item.item.payload);
        }
        self.observe_parked_child_lifecycle(key, notification).await;
        if !affects_stream {
            return;
        }
        if !receives
            || matches!(
                notification,
                ServerNotification::ThreadReverted(_)
                    | ServerNotification::ThreadSettingsUpdated(_)
                    | ServerNotification::ThreadProjectUpdated(_)
                    | ServerNotification::ThreadAttachmentUpdated(_)
                    | ServerNotification::ThreadStarted(_)
                    | ServerNotification::TurnModerationMetadata(_)
                    | ServerNotification::ThreadRealtimeStarted(_)
            )
        {
            self.invalidate_parked_view(key);
        } else {
            self.handle_background_notification(key, live.into_owned());
        }
    }
}

impl BackendThreads {
    /// Replay-only stores end with their original turn. A subscribed root view
    /// continues across turn boundaries until its stream detaches or loses events.
    async fn observe_parked_notification(
        &mut self,
        key: ThreadKey,
        notification: &ServerNotification,
        views: &ThreadViews,
    ) -> bool {
        let Some(parked) = self.parked_stores.get(&key) else {
            return false;
        };
        let has_view = views.owns_parked_view(key, &parked.store);
        let subscribed = has_view || parked.invalidated.is_some();
        let mut store = parked.store.lock().await;
        store.poll_cloud_turn();
        let ended = matches!(
            notification,
            ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadDeleted(_)
        );
        // A resident view can start a new turn after observing the previous completion.
        let unexpected_start = matches!(notification, ServerNotification::TurnStarted(start)
            if store.parked_cloud_probe.is_none()
                && store.active_turn_id().map_or(!subscribed, |active| active != start.turn.id));
        store.push_notification_ref(notification);
        if unexpected_start && subscribed {
            // A missing completion invalidates replay, but the server still owns this stream.
            store.buffer_truncated = true;
            return false;
        }
        if ended
            || unexpected_start
            || (!subscribed && (store.buffer_truncated || !store.has_parked_turn()))
        {
            drop(store);
            self.retire_parked_subscription(key);
            return false;
        }
        has_view
    }
}
