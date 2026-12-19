//! Retains overview membership for this TUI, independently of server subscriptions.
//! Each backend owns its initialization and discovery cursor. A bounded recent seed runs
//! at startup, after reconnect, and after event lag. Reopening also checks the
//! newest rows on parked backends.
//! Discovery merges into retained membership without evicting rows.

use super::App;
use super::agents_overview::BlankRelease;
use super::agents_overview::has_task_content;
use super::agents_overview::has_task_status;
use super::agents_overview_details::preview_agent_message;
use super::agents_overview_discovery::AgentsOverviewDiscovery;
use super::agents_overview_discovery::is_overview_root;
use super::agents_overview_discovery::list_pinned_threads;
use super::agents_overview_pins::SharedPins;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use crate::app_event::AgentsOverviewThreadRefresh;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::backend_id::BackendId;
use crate::chatwidget::ChatWidget;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadLoadedListParams;
use codex_app_server_protocol::ThreadLoadedListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::TurnsPage;
use codex_protocol::ThreadId;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;

const RECENT_DETAIL_LIMIT: usize = 10;

// Listing supplies membership and row metadata without replaying every historical rollout.
// Keep transcript previews fresh for recent and loaded tasks, plus notification-targeted reads.
fn detail_thread_ids<'a>(threads: impl Iterator<Item = &'a Thread>) -> Vec<ThreadId> {
    let mut threads: Vec<_> = threads.collect();
    threads.sort_by(|left, right| {
        right
            .recency_at
            .unwrap_or(right.updated_at)
            .cmp(&left.recency_at.unwrap_or(left.updated_at))
            .then_with(|| right.id.cmp(&left.id))
    });
    threads
        .into_iter()
        .enumerate()
        .filter(|(index, thread)| {
            *index < RECENT_DETAIL_LIMIT || thread.status != ThreadStatus::NotLoaded
        })
        .filter_map(|(_, thread)| ThreadId::from_string(&thread.id).ok())
        .collect()
}

pub(super) fn establishes_task(notification: &ServerNotification) -> bool {
    match notification {
        ServerNotification::ThreadStarted(n) => !n.thread.ephemeral && has_task_content(&n.thread),
        ServerNotification::TurnStarted(_)
        | ServerNotification::TurnCompleted(_)
        | ServerNotification::ThreadGoalUpdated(_)
        | ServerNotification::ThreadUnarchived(_) => true,
        ServerNotification::ThreadNameUpdated(n) => n.thread_name.is_some(),
        ServerNotification::ThreadSectionChanged(n) => n.section_id.is_some(),
        ServerNotification::ThreadStatusChanged(n) => has_task_status(&n.status),
        _ => false,
    }
}

impl App {
    /// Hand off the draft highlight to a real row even if thread/started is still queued.
    pub(super) fn show_started_task(&mut self, thread_id: ThreadId, thread: Thread) {
        if self.agents_overview.workspace.is_open() {
            if !thread.ephemeral {
                self.threads
                    .overview
                    .threads
                    .entry(thread_id)
                    .or_default()
                    .get_or_insert(thread);
            }
            self.repaint_agents_overview();
        }
    }

    pub(super) fn remove_agents_overview_thread(&mut self, thread_id: ThreadId) {
        self.prepare_agents_overview_removal(&std::collections::HashSet::from([thread_id]));
        self.threads.overview.search_matches.remove(&thread_id);
        self.threads.overview.archived_threads.remove(&thread_id);
        self.threads
            .overview
            .archived_pins
            .retain(|id| *id != thread_id);
        self.threads.overview.removed_threads.insert(thread_id);
        self.threads
            .overview
            .refresh_notifications
            .remove(&thread_id);
        self.threads.overview.unread.remove(&thread_id);
        if let Some(Some(thread)) = self.threads.overview.threads.remove(&thread_id)
            && is_overview_root(&thread)
            && !self.threads.overview.hidden_threads.contains(&thread_id)
            && (has_task_content(&thread)
                || self.threads.overview.established_tasks.contains(&thread_id)
                || self.agents_overview.visible_thread_ids.contains(&thread_id))
            && let Some(owner) = self.backend_registry.owner(thread_id)
        {
            *self
                .agents_overview
                .refill_by_backend
                .entry(owner)
                .or_default() += 1;
        }
    }

    pub(super) fn show_more_agents_overview(&mut self, _app_server: &AppServerSession) {
        let owners: Vec<_> = self
            .agents_overview
            .discovery
            .iter()
            .filter_map(|(owner, discovery)| discovery.has_more().then_some(*owner))
            .collect();
        for owner in owners {
            if let Some(handle) = self.backend_registry.request_handle(owner) {
                if self.agents_overview.refill_count(owner) == 0 {
                    self.agents_overview.show_more_backends.insert(owner);
                }
                self.start_agents_overview_refresh_for_backend(owner, handle);
            }
        }
    }

    /// Returns whether to refresh task metadata or the shared pin order.
    pub(super) fn track_agents_overview_notification(
        &mut self,
        notification: &ServerNotification,
    ) -> bool {
        let ServerNotificationThreadTarget::Thread(thread_id) =
            server_notification_thread_target(notification)
        else {
            return false;
        };
        let owner = self.backend_registry.owner(thread_id);
        let overview = &mut self.threads.overview;
        let mut newly_visible = false;
        if let ServerNotification::ThreadStarted(n) = notification
            && !overview.should_retain(thread_id, &n.thread)
        {
            return false;
        }
        if establishes_task(notification) {
            if let Some(owner) = owner
                && let Some(BlankRelease::Unsubscribing(_)) = overview
                    .pending_blank_releases
                    .remove(&owner.thread(thread_id))
            {
                // The server may already have detached us. Keep the task but resume it on selection.
                overview.blank_sessions.remove(&thread_id);
            }
            // Another client can start work while the server awaits idle unload.
            let restored = overview.clear_unused_startup(thread_id);
            // Activity can belong to a temporary helper. Confirm the source before retaining it.
            let probe = !overview.threads.contains_key(&thread_id)
                && matches!(
                    notification,
                    ServerNotification::ThreadStatusChanged(_)
                        | ServerNotification::TurnStarted(_)
                        | ServerNotification::TurnCompleted(_)
                );
            if !overview.removed_threads.contains(&thread_id)
                && !overview.archived_threads.contains(&thread_id)
                && (probe || overview.established_tasks.insert(thread_id) || restored)
            {
                overview.refresh_thread_ids.insert(thread_id);
                newly_visible = true;
            }
        }
        if matches!(
            notification,
            ServerNotification::TurnStarted(_)
                | ServerNotification::ThreadClosed(_)
                | ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadDeleted(_)
        ) {
            self.threads.overview.blank_sessions.remove(&thread_id);
            self.threads
                .overview
                .draft_cloud_environments
                .remove(&thread_id);
        }
        if matches!(
            notification,
            ServerNotification::ThreadNameUpdated(_)
                | ServerNotification::ThreadStarted(_)
                | ServerNotification::ThreadDeleted(_)
                | ServerNotification::ThreadStatusChanged(_)
                | ServerNotification::ThreadSettingsUpdated(_)
        ) {
            self.invalidate_search_starts(owner);
        }
        self.track_agents_overview_activity(thread_id, notification);
        let thread = self
            .threads
            .overview
            .threads
            .get_mut(&thread_id)
            .and_then(Option::as_mut)
            .or_else(|| self.threads.overview.search_matches.get_mut(&thread_id));
        match notification {
            ServerNotification::ThreadReadStateChanged(change) => {
                if let Some(search) = &mut self
                    .agents_overview
                    .view_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .history
                {
                    search.changed_receipts.insert(thread_id);
                }
                if change.read_state.first_unread.is_some() {
                    self.threads.overview.unread.insert(thread_id);
                } else {
                    self.threads.overview.unread.remove(&thread_id);
                }
                self.repaint_agents_overview();
            }
            ServerNotification::ThreadTokenUsageUpdated(usage) => {
                if self.threads.overview.threads.contains_key(&thread_id) {
                    self.threads
                        .overview
                        .usage
                        .entry(thread_id)
                        .or_default()
                        .tokens = Some(usage.token_usage.total.clone());
                    self.repaint_agents_overview();
                }
            }
            ServerNotification::ThreadStarted(started) => {
                if started.thread.ephemeral {
                    return false;
                }
                if let Some(search) = &mut self
                    .agents_overview
                    .view_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .history
                {
                    search.archive_changes.insert(thread_id);
                }
                self.threads.overview.removed_threads.remove(&thread_id);
                self.threads.overview.archived_threads.remove(&thread_id);
                let mut metadata = started.thread.clone();
                metadata.turns.clear();
                // A named /new sets the name after thread/start, before we drain notifications.
                if metadata.name.is_none()
                    && self
                        .threads
                        .overview
                        .blank_sessions
                        .contains_key(&thread_id)
                    && let Some(existing) = thread
                {
                    metadata.name.clone_from(&existing.name);
                }
                self.threads.overview.search_matches.remove(&thread_id);
                self.threads
                    .overview
                    .threads
                    .insert(thread_id, Some(metadata));
            }
            ServerNotification::ThreadArchived(_) | ServerNotification::ThreadDeleted(_) => {
                self.threads.overview.clear_unused_startup(thread_id);
                self.threads
                    .overview
                    .requested_permission_profiles
                    .remove(&thread_id);
                self.threads
                    .overview
                    .selected_permission_profiles
                    .remove(&thread_id);
                self.threads.overview.activity.remove(&thread_id);
                self.threads.overview.last_messages.remove(&thread_id);
                self.threads.overview.usage.remove(&thread_id);
                if matches!(notification, ServerNotification::ThreadArchived(_)) {
                    self.archive_agents_overview_thread(thread_id);
                } else {
                    self.remove_agents_overview_thread(thread_id);
                }
                self.threads.overview.refresh_thread_ids.remove(&thread_id);
            }
            ServerNotification::ThreadUnarchived(_) => {
                self.unarchive_agents_overview_thread(thread_id);
            }
            ServerNotification::ThreadClosed(_) => {
                self.threads
                    .overview
                    .requested_permission_profiles
                    .remove(&thread_id);
                if let Some(message) = self
                    .threads
                    .overview
                    .activity
                    .remove(&thread_id)
                    .and_then(|activity| activity.last_message)
                {
                    self.threads
                        .overview
                        .last_messages
                        .insert(thread_id, message);
                }
                if let Some(usage) = self.threads.overview.usage.get_mut(&thread_id) {
                    usage.tokens = None;
                }
                if let Some(thread) = thread {
                    thread.status = ThreadStatus::NotLoaded;
                }
            }
            ServerNotification::ThreadReverted(_) => {
                self.threads.overview.activity.remove(&thread_id);
                self.threads.overview.last_messages.remove(&thread_id);
                if let Some(usage) = self.threads.overview.usage.get_mut(&thread_id) {
                    usage.tokens = None;
                }
                self.repaint_agents_overview();
            }
            ServerNotification::ThreadStatusChanged(status) => {
                if let Some(thread) = thread {
                    thread.status = status.status.clone();
                }
            }
            ServerNotification::ThreadNameUpdated(name) => {
                if let Some(thread) = thread {
                    thread.name.clone_from(&name.thread_name);
                }
            }
            ServerNotification::ThreadSettingsUpdated(settings) => {
                if !self
                    .threads
                    .pending_server_profiles
                    .contains_key(&thread_id)
                    && !self
                        .threads
                        .overview
                        .requested_permission_profiles
                        .contains_key(&thread_id)
                    && self
                        .threads
                        .overview
                        .selected_permission_profiles
                        .get(&thread_id)
                        != settings
                            .thread_settings
                            .active_permission_profile
                            .as_ref()
                            .map(|profile| &profile.id)
                {
                    self.threads
                        .overview
                        .selected_permission_profiles
                        .remove(&thread_id);
                }
                if let Some(thread) = thread {
                    thread.cwd.clone_from(&settings.thread_settings.cwd);
                    thread.model = Some(settings.thread_settings.model.clone());
                    thread
                        .model_provider
                        .clone_from(&settings.thread_settings.model_provider);
                }
            }
            // Moving or removing a shared pin can reorder tasks already in the list.
            ServerNotification::ThreadSectionChanged(_) => return true,
            _ => return newly_visible,
        }
        if !matches!(
            notification,
            ServerNotification::ThreadReverted(_)
                | ServerNotification::ThreadTokenUsageUpdated(_)
                | ServerNotification::ThreadReadStateChanged(_)
        ) && self.threads.overview.threads.contains_key(&thread_id)
        {
            self.threads.overview.refresh_thread_ids.insert(thread_id);
        }
        if self.agents_overview.active_refresh.is_some() {
            // Replay the latest notification of each kind after the read, in arrival order.
            // This also protects sessions whose metadata has not arrived in the initial seed.
            let pending = self
                .threads
                .overview
                .refresh_notifications
                .entry(thread_id)
                .or_default();
            pending.retain(|previous| {
                std::mem::discriminant(previous) != std::mem::discriminant(notification)
            });
            pending.push(notification.clone());
        }
        newly_visible
    }

    pub(super) fn refresh_agents_overview_threads(&mut self, app_server: &AppServerSession) {
        self.agents_overview.pin_refresh_requested = true;
        self.threads.overview.refresh_thread_ids.extend(
            self.threads
                .overview
                .threads
                .iter()
                .filter_map(|(id, thread)| thread.is_none().then_some(*id)),
        );
        self.threads
            .overview
            .refresh_thread_ids
            .extend(detail_thread_ids(
                self.threads.overview.threads.values().flatten(),
            ));
        self.start_agents_overview_refresh(app_server);
    }

    pub(super) fn refresh_changed_agents_overview_threads(
        &mut self,
        app_server: &AppServerSession,
    ) {
        if self.overview_selected_index().is_none() {
            return;
        }
        self.agents_overview.pin_refresh_requested = true;
        self.start_agents_overview_refresh(app_server);
    }

    fn start_agents_overview_refresh(&mut self, app_server: &AppServerSession) {
        if !self.reconnect.offline {
            self.backend_registry.connect(app_server);
        }
        let backend_id = app_server.backend_id();
        if let Some(handle) = self.backend_registry.request_handle(backend_id) {
            self.start_agents_overview_refresh_for_backend(backend_id, handle);
        }
        let owners: HashSet<_> = self
            .threads
            .overview
            .refresh_thread_ids
            .iter()
            .filter_map(|id| self.backend_registry.owner(*id))
            .chain(self.agents_overview.show_more_backends.iter().copied())
            .collect();
        for owner in owners {
            if owner != backend_id
                && let Some(handle) = self.backend_registry.request_handle(owner)
            {
                self.start_agents_overview_refresh_for_backend(owner, handle);
            }
        }
    }

    pub(super) fn start_agents_overview_refresh_for_backend(
        &mut self,
        backend_id: BackendId,
        request_handle: AppServerRequestHandle,
    ) {
        if self.reconnect.offline && self.selected_backend_id() == backend_id {
            return;
        }
        let visible = self.overview_selected_index().is_some();
        let overview = &mut self.agents_overview;
        let initialized = overview.initialized.contains(&backend_id);
        let source_has_more = overview
            .discovery
            .get(&backend_id)
            .is_none_or(AgentsOverviewDiscovery::has_more);
        if overview.cloud_rows.sign_in_required(backend_id) || (!visible && initialized) {
            return;
        }
        if overview.active_refresh.is_some() {
            if !overview.pending_refresh_backends.contains(&backend_id) {
                overview.pending_refresh_backends.push_back(backend_id);
            }
            return;
        }
        let cloud = matches!(&request_handle, AppServerRequestHandle::Cloud(_));
        let refill = overview.refill_count(backend_id);
        let page_requested = initialized
            && source_has_more
            && !overview.refresh_failed_backends.contains(&backend_id)
            && (refill > 0 || overview.show_more_backends.contains(&backend_id));
        let refresh_recent =
            !page_requested && overview.refresh_recent_backends.remove(&backend_id) && initialized;
        let queued = overview.pending_refresh_backends.contains(&backend_id);
        if queued {
            overview
                .pending_refresh_backends
                .retain(|id| *id != backend_id);
            overview.pin_refresh_requested = true;
        }
        let should_refresh = !initialized
            || refresh_recent
            || self.threads.overview.refresh_thread_ids.iter().any(|id| {
                self.backend_registry
                    .owner(*id)
                    .is_none_or(|owner| owner == backend_id)
            })
            || overview.show_more_backends.contains(&backend_id)
            || (refill > 0 && source_has_more)
            || overview.pin_refresh_requested;
        if !should_refresh {
            return;
        }

        if page_requested && overview.refresh_recent_backends.contains(&backend_id) {
            overview.pending_refresh_backends.push_back(backend_id);
        }
        // Don't probe disabled sections or resolve old device pins on every inventory tick.
        let refresh_older_pins = overview.pin_refresh_requested || !initialized;
        let mut pins = overview
            .pins_by_backend
            .get(&backend_id)
            .cloned()
            .unwrap_or_default();
        let refresh_pins = refresh_older_pins
            || !matches!(pins.shared, SharedPins::Disabled)
            || pins.device_file().is_none();
        let mut unread_rows = Vec::new();
        if std::mem::take(&mut self.agents_overview.pin_refresh_requested) {
            unread_rows.extend(
                self.agents_overview
                    .visible_thread_ids
                    .iter()
                    .copied()
                    .filter(|id| {
                        self.threads.overview.unread.contains(id)
                            && self
                                .backend_registry
                                .owner(*id)
                                .is_none_or(|owner| owner == backend_id)
                    }),
            );
        }
        let request_id = Uuid::new_v4();
        self.agents_overview.active_refresh = Some((request_id, backend_id));
        let show_more = !refresh_recent
            && refill == 0
            && source_has_more
            && self.agents_overview.show_more_backends.remove(&backend_id);
        self.agents_overview.refresh_show_more = show_more;
        self.agents_overview.active_refresh_recent = refresh_recent || (cloud && !initialized);
        let discover =
            refresh_recent || !initialized || show_more || (refill > 0 && source_has_more);
        let limit = if !refresh_recent && initialized && refill > 0 {
            refill.min(10)
        } else {
            10
        };
        let mut discovery = discover.then(|| {
            self.agents_overview
                .discovery
                .get(&backend_id)
                .cloned()
                .unwrap_or_default()
        });
        let (mut thread_ids, foreign_thread_ids) =
            std::mem::take(&mut self.threads.overview.refresh_thread_ids)
                .into_iter()
                .partition::<HashSet<_>, _>(|thread_id| {
                    self.backend_registry
                        .owner(*thread_id)
                        .is_none_or(|owner| owner == backend_id)
                });
        self.threads
            .overview
            .refresh_thread_ids
            .extend(foreign_thread_ids);
        self.agents_overview.active_refresh_thread_ids = thread_ids.clone();
        let retries = self.agents_overview.retry_reads.get(&backend_id);
        thread_ids.extend(retries.into_iter().flatten());
        let established = &thread_ids & &self.threads.overview.established_tasks;
        let mut retained = HashMap::new();
        let mut known = HashSet::new();
        if cloud {
            for (&id, row) in &self.threads.overview.threads {
                let Some(thread) = row else { continue };
                if self.backend_registry.owner(id) != Some(backend_id) {
                    continue;
                }
                if initialized
                    && !self.threads.overview.archived_threads.contains(&id)
                    && super::agents_overview_discovery::supports_pinning(thread, cloud)
                {
                    known.insert(id);
                }
                if !initialized || thread_ids.contains(&id) {
                    retained.insert(
                        id,
                        (
                            thread.clone(),
                            self.threads.overview.unread.contains(&id),
                            None,
                        ),
                    );
                }
            }
        }
        let app_event_tx = self.app_event_tx.clone();
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.loading = discover && !refresh_recent;
            state.initial_discovery_started_at = (!initialized).then(std::time::Instant::now);
        }
        let startup = self
            .threads
            .overview
            .unused_startup_thread
            .map(|(_, id)| id);
        let codex_home = self.local_settings.codex_home.clone();
        let refresh_task = tokio::spawn(async move {
            let result = async {
                let mut threads = HashMap::new();
                let mut last_messages = HashMap::new();
                let mut recent_seed_complete = true;
                let sections = if refresh_pins {
                    list_pinned_threads(&request_handle, /*archived*/ false).await
                } else {
                    Ok(None)
                };
                match sections {
                    Ok(Some(pinned_threads)) => {
                        let mut ids = Vec::with_capacity(pinned_threads.len());
                        for (thread, is_unread) in pinned_threads {
                            if let Ok(thread_id) = ThreadId::from_string(&thread.id) {
                                ids.push(thread_id);
                                threads.insert(thread_id, Some((thread, is_unread, None)));
                            }
                        }
                        pins.shared = SharedPins::Listed(ids);
                    }
                    Ok(None) => pins.shared = SharedPins::Disabled,
                    Err(error) => tracing::warn!(%error, "failed to list pinned agent threads"),
                }
                if let Some(discovery) = &mut discovery {
                    let loaded = async {
                        if initialized {
                            return Ok(ThreadLoadedListResponse {
                                data: Vec::new(),
                                next_cursor: None,
                            });
                        }
                        request_handle
                            .request_typed::<ThreadLoadedListResponse>(
                                ClientRequest::ThreadLoadedList {
                                    request_id: RequestId::String(Uuid::new_v4().to_string()),
                                    params: ThreadLoadedListParams {
                                        cursor: None,
                                        limit: None,
                                    },
                                },
                            )
                            .await
                    };
                    let page = discovery.next_overview_page(&request_handle, limit, refresh_recent);
                    let (loaded, (recent, complete)) = tokio::join!(loaded, page);
                    let loaded = loaded.map_err(|error| error.to_string())?;
                    recent_seed_complete = complete;
                    thread_ids.extend(
                        loaded
                            .data
                            .into_iter()
                            .filter_map(|id| ThreadId::from_string(&id).ok()),
                    );
                    thread_ids.extend(detail_thread_ids(recent.iter().map(|(thread, _)| thread)));
                    for (thread, is_unread) in recent {
                        if let Ok(thread_id) = ThreadId::from_string(&thread.id) {
                            threads.insert(thread_id, Some((thread, is_unread, None)));
                        }
                    }
                }

                pins.load_device(
                    &request_handle,
                    &codex_home,
                    known,
                    &mut threads,
                    discovery
                        .as_mut()
                        .filter(|_| refresh_older_pins || refresh_recent),
                    refresh_older_pins,
                )
                .await;

                if let Some(page) = &mut discovery {
                    page.listed_startup = startup.filter(|id| threads.contains_key(id));
                    if cloud {
                        page.fresh_cloud_page_ids = threads.keys().copied().collect();
                    } else {
                        page.listed_local_tasks = threads.keys().copied().collect();
                    }
                }

                // Recheck dots on older rows without fetching their transcript previews.
                unread_rows.retain(|id| !threads.contains_key(id) && !thread_ids.contains(id));
                let cleared_unread = futures::stream::iter(unread_rows)
                    .map(async |id| {
                        let response: ThreadReadResponse = request_handle
                            .request_typed(ClientRequest::ThreadRead {
                                request_id: RequestId::String(Uuid::new_v4().to_string()),
                                params: ThreadReadParams {
                                    thread_id: id.to_string(),
                                    include_turns: false,
                                },
                            })
                            .await
                            .ok()?;
                        response.read_state?.first_unread.is_none().then_some(id)
                    })
                    .buffer_unordered(16)
                    .filter_map(std::future::ready)
                    .collect()
                    .await;
                let mut reads = tokio::task::JoinSet::new();
                for thread_id in thread_ids {
                    let fresh = threads.contains_key(&thread_id);
                    let known_task = fresh || established.contains(&thread_id);
                    let listed = threads
                        .get(&thread_id)
                        .filter(|_| cloud)
                        .cloned()
                        .flatten()
                        .or_else(|| retained.remove(&thread_id));
                    let request_handle = request_handle.clone();
                    reads.spawn(async move {
                        match request_handle
                            .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
                                request_id: RequestId::String(Uuid::new_v4().to_string()),
                                params: ThreadReadParams {
                                    thread_id: thread_id.to_string(),
                                    include_turns: false,
                                },
                            })
                            .await
                        {
                            Ok(mut response) => {
                                let mut latest_prompt = None;
                                let mut last_message = None;
                                // Only fetch previews for tasks we can already show. Even a
                                // one-turn page would replay an entire legacy rollout.
                                if response.thread.history_mode == ThreadHistoryMode::Paginated
                                    && (known_task
                                        || has_task_content(&response.thread)
                                        || !is_overview_root(&response.thread))
                                    && let Ok(turns) = request_handle
                                        .request_typed::<TurnsPage>(
                                            ClientRequest::ThreadTurnsList {
                                                request_id: RequestId::String(
                                                    Uuid::new_v4().to_string(),
                                                ),
                                                params: ThreadTurnsListParams {
                                                    thread_id: thread_id.to_string(),
                                                    defer_images: false,
                                                    cursor: None,
                                                    limit: Some(1),
                                                    sort_direction: None,
                                                    items_view: None,
                                                },
                                            },
                                        )
                                        .await
                                    && let Some(turn) = turns.data.first()
                                {
                                    if let Some(ThreadItemPayload::UserMessage {
                                        content, ..
                                    }) = turn.item_payloads().next()
                                    {
                                        latest_prompt =
                                            Some(super::agents_overview_details::preview_markdown(
                                                &ChatWidget::user_message_display_from_inputs(
                                                    content,
                                                )
                                                .message,
                                            ));
                                    }
                                    last_message =
                                        turn.item_payloads().rev().find_map(|item| match item {
                                            ThreadItemPayload::AgentMessage { text, .. } => {
                                                Some(preview_agent_message(text))
                                            }
                                            _ => None,
                                        });
                                }
                                let mut unread = response
                                    .read_state
                                    .is_some_and(|state| state.first_unread.is_some());
                                if let Some((thread, listed_unread, _)) = listed {
                                    response.thread.name = thread.name;
                                    response.thread.updated_at = thread.updated_at;
                                    response.thread.recency_at = thread.recency_at;
                                    if fresh {
                                        response.thread.section = thread.section;
                                        response.thread.section_entered_at =
                                            thread.section_entered_at;
                                    }
                                    unread = listed_unread;
                                }
                                Some((
                                    thread_id,
                                    Some((response.thread, unread, latest_prompt)),
                                    last_message,
                                ))
                            }
                            Err(error)
                                if cloud
                                    && crate::app_server_session::is_detached_cloud_thread_read(
                                        &error,
                                    ) =>
                            {
                                None
                            }
                            Err(error) => {
                                tracing::warn!(%thread_id, %error, "failed to read agent thread");
                                (!fresh && !Self::is_terminal_thread_read_error(&error.into()))
                                    .then_some((thread_id, None, None))
                            }
                        }
                    });
                    if reads.len() >= 16
                        && let Some(Ok(Some((thread_id, thread, last_message)))) =
                            reads.join_next().await
                    {
                        threads.insert(thread_id, thread);
                        if let Some(message) = last_message {
                            last_messages.insert(thread_id, message);
                        }
                    }
                }
                while let Some(result) = reads.join_next().await {
                    if let Ok(Some((thread_id, thread, last_message))) = result {
                        threads.insert(thread_id, thread);
                        if let Some(message) = last_message {
                            last_messages.insert(thread_id, message);
                        }
                    }
                }
                Ok(AgentsOverviewThreadRefresh {
                    cleared_unread,
                    threads,
                    last_messages,
                    recent_seed_complete,
                    discovery,
                    pinned_thread_ids: Some(pins),
                })
            }
            .await;
            app_event_tx.send(AppEvent::AgentsOverviewThreadsLoaded { request_id, result });
        });
        self.agents_overview.refresh_task = Some(refresh_task);
    }
}
