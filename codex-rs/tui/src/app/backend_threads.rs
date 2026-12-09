//! Retained state for TUI conversations.
use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use codex_app_server_client::AppServerEvent;

impl App {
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
                    if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
                        let mut store = channel.store.lock().await;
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
        Ok(true)
    }

    pub(super) async fn detach_idle_threads_for_navigation(
        &mut self,
        session: &mut AppServerSession,
        destination: ThreadId,
    ) {
        let owner = session.backend_id();
        for (id, channel) in &self.threads.thread_event_channels {
            if *id == destination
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
        self.detach_current_thread_for_navigation(session, Some(destination))
            .await;
    }
}

#[derive(Default)]
pub(super) struct BackendThreads {
    pub(super) overview: agents_overview::OverviewThreads,
    pub(super) thread_event_channels: HashMap<ThreadId, ThreadEventChannel>,
    /// Stores of subscribed running turns whose root channels were reset by navigation.
    pub(super) parked_stores: HashMap<ThreadKey, Arc<Mutex<ThreadEventStore>>>,
    pub(super) thread_event_listener_tasks: HashMap<ThreadId, JoinHandle<()>>,
    pub(super) agent_navigation: AgentNavigationState,
    /// In-flight remote selections; confirmed settings live in each task's server snapshot.
    pub(super) pending_server_profiles: HashMap<ThreadId, PermissionProfileSelection>,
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
    pub(super) async fn prune_parked_stores(&mut self) {
        let mut idle = Vec::new();
        for (key, store) in &self.parked_stores {
            if !store.lock().await.has_parked_turn() {
                idle.push(*key);
            }
        }
        for key in idle {
            self.parked_stores.remove(&key);
        }
    }

    pub(super) fn forget_parked_stores(&mut self, owner: BackendId) {
        self.parked_stores.retain(|key, _| key.backend_id != owner);
    }

    /// Feed the existing replay buffer even after the root has lost its UI receiver.
    /// History takes over on completion or when the stream is no longer continuous.
    pub(super) async fn observe_parked_event(&mut self, owner: BackendId, event: &AppServerEvent) {
        use super::app_server_event_targets::ServerNotificationThreadTarget;
        use super::app_server_event_targets::server_notification_thread_target;
        if self.parked_stores.is_empty() {
            return;
        }
        let notification = match event {
            AppServerEvent::ServerNotification(n) => n.as_ref(),
            AppServerEvent::CloudInventoryChanged(Some(n))
                if matches!(
                    n.as_ref(),
                    ServerNotification::ThreadArchived(_) | ServerNotification::ThreadDeleted(_)
                ) =>
            {
                n.as_ref()
            }
            AppServerEvent::Lagged { .. } | AppServerEvent::Disconnected { .. } => {
                self.forget_parked_stores(owner);
                return;
            }
            AppServerEvent::ThreadStreamDisconnected(error) => {
                if let Ok(id) = ThreadId::from_string(&error.thread_id) {
                    self.parked_stores.remove(&owner.thread(id));
                }
                return;
            }
            AppServerEvent::ThreadStreamReconnected(id) => {
                if let Ok(id) = ThreadId::from_string(id) {
                    self.parked_stores.remove(&owner.thread(id));
                }
                return;
            }
            AppServerEvent::CloudInventoryChanged(_) | AppServerEvent::ServerRequest(_) => return,
        };
        let ServerNotificationThreadTarget::Thread(id) =
            server_notification_thread_target(notification)
        else {
            return;
        };
        let key = owner.thread(id);
        let Some(store) = self.parked_stores.get(&key) else {
            return;
        };
        let mut store = store.lock().await;
        store.poll_cloud_turn();
        let ended = matches!(
            notification,
            ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadDeleted(_)
        ) || matches!(notification, ServerNotification::TurnStarted(n)
                if store.parked_cloud_probe.is_none() && store.active_turn_id() != Some(n.turn.id.as_str()));
        store.push_notification_ref(notification);
        if ended || store.buffer_truncated || !store.has_parked_turn() {
            drop(store);
            self.parked_stores.remove(&key);
        }
    }
}
