//! Replace one backend transport and retire requests tied to its old connection.

use super::*;
use crate::backend_id::BackendId;

impl App {
    pub(super) fn clear_disconnected_overview(&mut self, backend_id: BackendId) {
        let displayed = self.selected_backend_id();
        let registry = &self.backend_registry;
        let other_backend = |id: &ThreadId| registry.owner(*id).unwrap_or(displayed) != backend_id;
        let overview = &mut self.threads.overview;
        overview
            .refresh_notifications
            .retain(|id, _| other_backend(id));
        overview.usage.retain(|id, _| other_backend(id));
        overview.activity.retain(|id, _| other_backend(id));
        overview.last_messages.retain(|id, _| other_backend(id));
        overview.blank_sessions.retain(|id, _| other_backend(id));
    }

    // An interrupted fork may finish while a different task is visible. Check before
    // exposing Retry on its parent, even if the normal completion is still queued.
    pub(in crate::app) async fn recover_parked_fork(&mut self, parent: ThreadId) {
        let owner = self.selected_backend_id();
        let returning = self.sidebar_parent() == Some(parent);
        if let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
            && let Some(creation) = &mut pane.creation
            && creation.owner == owner
            && creation.request().is_none()
            && let Some(mut saved) = creation.saved.take_if(|rx| returning || !rx.is_empty())
            && let Ok(mut session) = saved.try_recv()
        {
            let child = session.thread_id;
            if !self.owns_thread_for_routing(child)
                && self.claim_thread_owner(owner.thread(child)).is_ok()
                && let Some(pane) = self.threads.sidebars.get_mut(&Some(parent))
            {
                let mut side = side::SideThreadState::new(parent);
                side.storage = crate::app_server_session::SideChatStorage::Attached;
                side.opening_message = pane.creation.take().and_then(|creation| creation.message);
                pane.add_tab(child);
                self.threads.side_threads.insert(child, side);
                let channel = self.ensure_thread_channel(child);
                channel.backend_id = Some(owner);
                channel.mark_replay_only();
                session.read_only_history = true;
                let mut store = channel.store.lock().await;
                Self::install_side_thread_snapshot(&mut store, session, Vec::new());
            }
        }
    }

    pub(in crate::app) async fn install_reconnected_session(
        &mut self,
        app_server: &mut AppServerSession,
        mut session: AppServerSession,
        archived_thread: Option<ThreadId>,
    ) {
        let reconnecting = session.backend_id();
        let displayed = self.selected_backend_id();
        for (parent, pane) in &mut self.threads.sidebars {
            if let Some(creation) = pane.creation.as_mut()
                && creation.owner == reconnecting
                && creation.request().is_some()
            {
                creation.saved.take_if(|_| displayed == reconnecting);
                creation.state = sidebar::CreationState::Failed {
                    message: "Lost the connection while creating the side chat.".into(),
                    cleanup: None,
                };
            }
            if reconnecting != displayed
                && parent.and_then(|id| self.backend_registry.owner(id)) != Some(reconnecting)
            {
                continue;
            }
            pane.invalidate_discovery(Some(reconnecting));
            pane.opening = None;
            pane.desktop_click = None;
            pane.focus_document_request = None;
            pane.agents.pending_link = None;
            if let Some(tab) = pane.diff_tab() {
                pane.remove_document(tab);
            }
            for (tab, doc) in &mut pane.documents {
                if let Some(parent) = parent
                    && doc.backend == reconnecting
                    && !doc.model_loading()
                {
                    doc.subscribe(*tab, *parent, &session, self.app_event_tx.clone());
                } else if doc.backend == reconnecting || !doc.is_cloud_file() {
                    doc.connection_replaced();
                }
            }
            if let Some(files) = &mut pane.files {
                files.connection_replaced();
            }
        }
        session.inherit_task_tool_capabilities(app_server);
        *app_server = session;
        // The old connection owned these subscriptions. Finish local cleanup without
        // unsubscribing any thread that was just resumed on the new connection.
        for (key, release) in &mut self.threads.overview.pending_blank_releases {
            if key.backend_id == reconnecting {
                *release = agents_overview::BlankRelease::Released;
            }
        }
        self.threads.forget_parked_stores(reconnecting);
        let registry = &self.backend_registry;
        // Unattributed legacy state belongs to the displayed backend.
        let keep = |thread: ThreadId| registry.owner(thread).unwrap_or(displayed) != reconnecting;
        self.threads
            .pending_app_server_requests
            .retain_threads(|id| ThreadId::from_string(id).is_ok_and(keep));
        self.threads
            .temporary_structured_requests
            .retain(|thread, _| keep(*thread));
        self.threads
            .pending_thread_titles
            .retain(|(thread, _), cancellation| {
                if keep(*thread) {
                    true
                } else {
                    cancellation.cancel();
                    false
                }
            });
        self.threads
            .overview
            .dispatched_requests
            .retain(|thread, _| keep(*thread));
        for (key, input) in &mut self.threads.input_states {
            if key.backend_id == reconnecting {
                input.reconnect_pending = true;
            }
        }
        // Move cached UI state into fresh channels. Old producers retain the old sender/store,
        // so their late requests cannot leak into recovery.
        for (&thread_id, channel) in &mut self.threads.thread_event_channels {
            if registry
                .owner(thread_id)
                .or(channel.backend_id)
                .unwrap_or(displayed)
                != reconnecting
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
    }

    pub(super) fn register_reconnected_backend(&mut self, app_server: &AppServerSession) {
        // Discover tasks whose notifications were missed, without clearing retained rows.
        self.reset_agents_overview_discovery(app_server.backend_id());
        self.backend_registry.connect(app_server);
        // Only accept fresh task-tool calls once this connection and its event queue are adopted.
        let sender = self.backend_completion_sender(app_server.backend_id());
        if let ThreadToolTransport::Mcp(server) = app_server.thread_tool_transport() {
            server.reconnect(
                app_server.request_handle(),
                app_server.task_tool_sender(sender),
            );
        }
    }
}
