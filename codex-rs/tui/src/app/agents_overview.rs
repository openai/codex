//! Overview of recent and locally retained sessions across registered backends.
//! Selecting a task on another backend prepares its owner before switching the UI.
//! Only the immediate attachment of a dashboard-created task is treated as fresh.

#[path = "agents_overview_new.rs"]
mod new;
pub(crate) use new::PendingWorktree;

#[path = "agents_overview_errors.rs"]
mod errors;

#[path = "agents_overview_loading.rs"]
mod loading;

#[path = "agents_overview_selection.rs"]
mod selection;

use super::agents_overview_discovery::AgentsOverviewDiscovery;
use super::agents_overview_discovery::is_overview_root;
use super::agents_overview_discovery::is_visible_in_agents_overview;
use super::agents_overview_discovery::supports_pinning;
use super::agents_overview_pins::OverviewPins;
use super::agents_overview_pins::SharedPins;
use super::agents_overview_view::AgentsOverviewGroup;
use super::agents_overview_view::AgentsOverviewRow;
use super::agents_overview_view::AgentsOverviewView;
use super::agents_overview_view::AgentsOverviewViewState;
use super::app_server_requests::BufferedServerRequest;
use super::session_lifecycle::ThreadAttachPresentation;
use super::*;
use crate::app_event::AgentsOverviewThreadRefresh;
use crate::app_event::CloudTaskFocus;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::bottom_pane::BottomPaneView;
use crate::chatwidget::ThreadInputStateRestoreMode;
use crate::local_settings::LocalSettings;
use crate::startup_draft::StartupDraftPump;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::Thread;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadStatus as Status;
use codex_protocol::protocol::SubAgentSource;
use futures::FutureExt;
use std::collections::VecDeque;
use tokio::sync::oneshot;

pub(crate) const AGENTS_OVERVIEW_VIEW_ID: &str = "agents-overview";
pub(super) const CLOUD_ARCHIVE_LOGIN_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 8);

/// A successful archive can also detach a primary discovered by its ancestry check.
type ArchiveOutcome = Result<Option<ThreadId>, String>;

pub(super) struct PendingArchive {
    pub(super) preflight_by: tokio::time::Instant,
    /// Protect a resumed chat with missing ancestry without assuming it was removed.
    pub(super) unchecked_primary: Option<ThreadId>,
    pub(super) targets: HashSet<ThreadId>,
    pub(super) restored: HashSet<ThreadId>,
    pub(super) input_hold: Option<(ThreadKey, Arc<()>)>,
    pub(super) resume: Option<SessionTarget>,
    pub(super) outcome: futures::future::Shared<oneshot::Receiver<ArchiveOutcome>>,
}

impl PendingArchive {
    pub(super) fn protects(&self, id: &ThreadId) -> bool {
        (self.targets.contains(id) || self.unchecked_primary == Some(*id))
            && !self.restored.contains(id)
    }
}

#[derive(Default)]
pub(super) struct OverviewThreads {
    /// Tasks discovered in history or observed doing work, even before a preview arrives.
    pub(super) established_tasks: HashSet<ThreadId>,
    /// Unsent input belongs to this window and may be cleared without starting work.
    draft_tasks: HashSet<ThreadId>,
    /// Missing metadata records a local resume until the next metadata refresh.
    pub(super) threads: HashMap<ThreadId, Option<Thread>>,
    pub(super) search_matches: HashMap<ThreadId, Thread>,
    /// Known archives survive query changes until a restoration or active search page.
    /// A removal without this marker is a deletion.
    pub(super) archived_threads: HashSet<ThreadId>,
    pub(super) archived_pins: Vec<ThreadId>,
    /// Lifecycle removals take precedence over delayed tool registration responses.
    pub(super) removed_threads: HashSet<ThreadId>,
    /// Local visibility only; activity and metadata refreshes never reveal hidden roots.
    pub(super) hidden_threads: HashSet<ThreadId>,
    /// Hide pending archives; retain their outcomes if shutdown beats event dispatch.
    pub(super) pending_archives: HashMap<ThreadKey, PendingArchive>,
    /// Either the UI or archive cleanup can submit the stop for the current call.
    pub(super) voice_stop: Option<ThreadId>,
    pub(super) unread: HashSet<ThreadId>,
    pub(super) last_messages: HashMap<ThreadId, String>,
    pub(super) usage: HashMap<ThreadId, super::agents_overview_usage::AgentsOverviewUsage>,
    pub(super) activity: HashMap<ThreadId, super::agents_overview_details::AgentsOverviewActivity>,
    pub(super) refresh_thread_ids: HashSet<ThreadId>,
    pub(super) refresh_notifications: HashMap<ThreadId, Vec<ServerNotification>>,
    /// Explicit permission-profile choices for new-session carryover, retained across navigation.
    pub(super) selected_permission_profiles: HashMap<ThreadId, String>,
    /// Accepted menu requests; unchanged settings may never produce a notification.
    pub(super) requested_permission_profiles: HashMap<ThreadId, PermissionProfileSelection>,
    /// Keep new tasks subscribed and reusable until a first turn makes them resumable.
    pub(super) blank_sessions: HashMap<ThreadId, crate::app_server_session::AppServerStartedThread>,
    /// Empty editors we left. Defer cleanup until the switch and any pin change finish.
    pub(super) pending_blank_releases: HashMap<ThreadKey, BlankRelease>,
    /// The launch session to release on a successful switch if it is still a blank.
    pub(super) unused_startup_thread: Option<(BackendId, ThreadId)>,
    /// A host switch carries this choice with the draft, but only its original backend can use it.
    pub(super) draft_cloud_environments:
        HashMap<ThreadId, (BackendId, codex_app_server_client::SavedEnvironment)>,
    pub(super) dispatched_requests: HashMap<ThreadId, Vec<BufferedServerRequest>>,
}

/// Keep the subscription and editor together until the owning connection releases it.
#[derive(Default)]
pub(super) enum BlankRelease {
    #[default]
    Queued,
    Unsubscribing(crate::app_server_session::BlankUnsubscribe),
    RetryAfter(Option<ThreadKey>),
    Released,
}

pub(super) fn has_task_status(status: &Status) -> bool {
    matches!(status, Status::Active { .. } | Status::SystemError)
}

pub(super) fn has_task_content(thread: &Thread) -> bool {
    !thread.preview.trim().is_empty()
        || !thread.name.as_deref().unwrap_or_default().trim().is_empty()
        || !thread.turns.is_empty()
        || thread.forked_from_id.is_some()
        || thread.section.is_some()
        || has_task_status(&thread.status)
}

impl OverviewThreads {
    // Like CloudRows::next, keep the RPC across select! calls. Cancelling the entry
    // also prevents a late completion from discarding a newly active editor.
    pub(super) async fn wait_for_blank_release(&mut self, current: Option<ThreadKey>) {
        use std::task::Poll;

        std::future::poll_fn(|cx| {
            for (key, release) in &mut self.pending_blank_releases {
                if let BlankRelease::Unsubscribing(request) = release
                    && let Poll::Ready(result) = request.poll(cx)
                {
                    *release = match result {
                        Ok(()) => {
                            self.blank_sessions.remove(&key.thread_id);
                            BlankRelease::Released
                        },
                        Err(error) => {
                            tracing::warn!(thread_id = %key.thread_id, %error, "failed to unsubscribe blank thread");
                            BlankRelease::RetryAfter(current)
                        }
                    };
                    return Poll::Ready(());
                }
            }
            Poll::Pending
        })
        .await
    }

    // Loaded sessions also include other windows' empty editors.
    pub(super) fn should_retain(&self, id: ThreadId, thread: &Thread) -> bool {
        !is_overview_root(thread)
            || has_task_content(thread)
            || self.established_tasks.contains(&id)
            || self.threads.contains_key(&id)
            || self.blank_sessions.contains_key(&id)
    }

    pub(super) fn update_draft(&mut self, id: ThreadId, has_draft: bool) -> bool {
        if has_draft && !self.established_tasks.contains(&id) {
            self.draft_tasks.insert(id)
        } else {
            self.draft_tasks.remove(&id)
        }
    }

    pub(super) fn listed(&self, id: ThreadId) -> Option<&Thread> {
        let row = self.threads.get(&id).and_then(Option::as_ref);
        row.or_else(|| self.search_matches.get(&id))
    }

    pub(super) fn start_archive(
        &mut self,
        key: ThreadKey,
        targets: HashSet<ThreadId>,
    ) -> (&mut PendingArchive, oneshot::Sender<ArchiveOutcome>) {
        let (sender, outcome) = oneshot::channel();
        let archive = PendingArchive {
            // Composer archives go straight to the worker. Command Center also checks before voice teardown.
            preflight_by: tokio::time::Instant::now(),
            unchecked_primary: None,
            targets,
            restored: HashSet::new(),
            input_hold: None,
            resume: None,
            outcome: outcome.shared(),
        };
        let entry = self.pending_archives.entry(key).insert_entry(archive);
        (entry.into_mut(), sender)
    }

    pub(super) fn is_archiving(&self, id: &ThreadId) -> bool {
        self.pending_archives
            .values()
            .any(|archive| archive.targets.contains(id) && !archive.restored.contains(id))
    }

    pub(super) fn archive_blocks_work(&self, key: ThreadKey) -> bool {
        self.pending_archives.iter().any(|(owner, archive)| {
            owner.backend_id == key.backend_id && archive.protects(&key.thread_id)
        })
    }

    pub(super) fn blocks_open(&self, id: &ThreadId) -> bool {
        self.pending_archives.values().any(|job| job.protects(id))
    }

    pub(super) fn blocks_archive(&self, key: ThreadKey) -> bool {
        self.pending_archives.contains_key(&key) || self.is_archiving(&key.thread_id)
    }

    pub(super) fn retain_search_match(&mut self, id: ThreadId) {
        if let Some(row) = self.search_matches.remove(&id) {
            self.threads.entry(id).or_default().get_or_insert(row);
        }
    }

    pub(super) fn is_unused_startup(&self, id: ThreadId) -> bool {
        self.unused_startup_thread
            .is_some_and(|(_, startup)| startup == id)
    }

    /// Stops launch cleanup for this task and reports whether cleanup had already hidden it.
    pub(super) fn clear_unused_startup(&mut self, id: ThreadId) -> bool {
        if !self.is_unused_startup(id) {
            return false;
        }
        self.unused_startup_thread = None;
        self.removed_threads.remove(&id)
    }

    pub(super) fn retain_listed_startup(&mut self, backend: BackendId, id: ThreadId) {
        if self.unused_startup_thread == Some((backend, id)) && !self.is_archiving(&id) {
            self.clear_unused_startup(id);
        }
    }
}

#[derive(Default)]
pub(super) struct AgentsOverviewState {
    pub(super) cloud_rows: super::cloud_rows::CloudRows,
    pub(super) workspace: super::conversation_workspace::Workspace,
    pub(super) cloud_previews: super::agents_overview_preload::CloudPreviews,
    pub(super) cloud_open: Option<Box<super::cloud_open::CloudOpen>>,
    /// Identifies the query that populated the cached search results.
    pub(super) search_id: Uuid,
    pub(super) pending_usage: Option<(ThreadId, Uuid)>,
    pub(super) usage_disabled: bool,
    pub(super) initialized: HashSet<BackendId>,
    pub(super) discovery: HashMap<BackendId, AgentsOverviewDiscovery>,
    pub(super) show_more_backends: HashSet<BackendId>,
    pub(super) refresh_show_more: bool,
    pub(super) refresh_recent_backends: HashSet<BackendId>,
    pub(super) cloud_inventory_dirty: HashSet<BackendId>,
    pub(super) active_refresh_recent: bool,
    pub(super) refresh_failed_backends: HashSet<BackendId>,
    /// Vacancies left by lifecycle removals, tracked by the backend that owned the row.
    pub(super) refill_by_backend: HashMap<BackendId, usize>,
    pub(super) active_refresh: Option<(Uuid, BackendId)>,
    /// Other backends queued while the shared overview refresh slot is occupied.
    pub(super) pending_refresh_backends: VecDeque<BackendId>,
    pub(super) pin_refresh_requested: bool,
    pub(super) active_refresh_thread_ids: HashSet<ThreadId>,
    pub(super) retry_reads: HashMap<BackendId, HashSet<ThreadId>>,
    pub(super) pins_by_backend: std::collections::BTreeMap<BackendId, OverviewPins>,
    pub(super) pending_pin_change: Option<(Uuid, BackendId)>,
    pub(super) refresh_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) rendered_full_screen: bool,
    pub(super) visible_thread_ids: Vec<ThreadId>,
    /// One-shot successor selected before a removal invalidates the displayed rows.
    pub(super) selection_after_removal: Option<ThreadId>,
    pub(super) view_state:
        Arc<std::sync::Mutex<super::agents_overview_view::AgentsOverviewViewState>>,
    pub(super) new_session_draft: Option<Box<StartupDraftPump>>,
}

impl AgentsOverviewState {
    pub(super) fn view(&self) -> std::sync::MutexGuard<'_, AgentsOverviewViewState> {
        let lock = self.view_state.lock();
        lock.unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn cloud_refresh_pending(&self, owner: BackendId) -> bool {
        (self.active_refresh_recent && self.active_refresh.is_some_and(|(_, id)| id == owner))
            || self
                .discovery
                .get(&owner)
                .is_some_and(AgentsOverviewDiscovery::has_cloud_refresh_pending)
    }

    pub(super) fn refill_count(&self, owner: BackendId) -> usize {
        self.refill_by_backend
            .get(&owner)
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn has_more(&self, registry: &super::backend_registry::BackendRegistry) -> bool {
        self.discovery.iter().any(|(owner, discovery)| {
            registry.request_handle(*owner).is_some() && discovery.has_more()
        })
    }
}

impl Drop for AgentsOverviewState {
    fn drop(&mut self) {
        if let Some(task) = self.refresh_task.take() {
            task.abort();
        }
    }
}

impl App {
    pub(super) fn agents_overview_present(&self) -> bool {
        self.chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID)
            .is_some()
    }

    /// Read the selected row from its host, even while a dialog has focus.
    pub(super) fn overview_selected_index(&self) -> Option<usize> {
        let workspace = &self.agents_overview.workspace;
        if workspace.is_open() {
            return workspace.selected_index();
        }
        self.chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID)
    }

    pub(super) fn overview_selected_thread_id(&self) -> Option<ThreadId> {
        let index = self.overview_selected_index()?;
        self.agents_overview.visible_thread_ids.get(index).copied()
    }

    pub(super) fn archive_blocks_chat(&self) -> bool {
        let blocked = |id| self.threads.overview.blocks_open(&id);
        self.current_displayed_thread_id()
            .is_some_and(|id| blocked(id) || self.root_thread_id().is_some_and(blocked))
    }

    pub(super) fn agents_overview_has_focus(&self) -> bool {
        self.workspace_center_owns_input()
            || self.chat_widget.active_view_is(AGENTS_OVERVIEW_VIEW_ID)
    }

    pub(super) fn open_agents_overview_from_key(
        &mut self,
        app_server: &AppServerSession,
        key: crate::key_hint::KeyBinding,
    ) {
        // Preserve existing arrow and offline Escape behavior. A Vim motion can
        // also be a task action, including Stop, on the newly focused list.
        if key != crate::key_hint::plain(crossterm::event::KeyCode::Left)
            && key != crate::key_hint::plain(crossterm::event::KeyCode::Esc)
        {
            self.chat_widget.set_view_transition_key_guard(
                crate::activation_key_guard::ActivationKeyGuard::for_task_action(
                    key,
                    std::time::Instant::now(),
                ),
            );
        }
        self.open_agents_overview(app_server);
    }

    pub(super) fn open_agents_overview(&mut self, app_server: &AppServerSession) {
        self.discover_dot_for_agents(app_server);
        let dock = self.local_settings.workspace_enabled(&self.config);
        let overview = &mut self.agents_overview;
        overview.refresh_workspace_groups();
        let threads = self
            .threads
            .overview
            .threads
            .values()
            .flatten()
            .cloned()
            .collect();
        let selected_thread_id = overview.selection_after_removal.take().or_else(|| {
            let index = overview.workspace.selected_index()?;
            overview.visible_thread_ids.get(index).copied()
        });
        let view = self.agents_overview_view(threads, selected_thread_id);
        self.agents_overview.visible_thread_ids = view.thread_ids();
        if dock {
            self.agents_overview.workspace.replace_view(view);
            self.agents_overview.workspace.focus_center();
            self.chat_widget.request_redraw();
        } else {
            self.chat_widget.show_bottom_pane_view(Box::new(view));
        }
        if self.reconnect.offline {
            self.reconnect.presentation = reconnect::ReconnectPresentation::Overview;
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.finish_loading();
            state.connection_notice = Some(self.offline_overview_notice());
        }
        let connected: Vec<_> = self
            .backend_registry
            .connected_backends()
            .filter(|owner| *owner != app_server.backend_id())
            .collect();
        self.agents_overview
            .refresh_recent_backends
            .extend(connected.iter().copied());
        if let Some(owner) = self.backend_registry.connected_cloud_owner() {
            if self.agents_overview.cloud_refresh_pending(owner) {
                self.cancel_agents_overview_refresh(owner);
            }
            if let Some(discovery) = self.agents_overview.discovery.get_mut(&owner) {
                discovery.restart_cloud_refresh();
            }
            self.agents_overview.cloud_inventory_dirty.remove(&owner);
            self.agents_overview.refresh_recent_backends.insert(owner);
        }
        self.refresh_agents_overview_threads(app_server);
        for owner in connected {
            if let Some(handle) = self.backend_registry.request_handle(owner) {
                self.start_agents_overview_refresh_for_backend(owner, handle);
            }
        }
    }

    pub(super) fn apply_agents_overview_thread_refresh(
        &mut self,
        _app_server: &AppServerSession,
        request_id: Uuid,
        result: Result<AgentsOverviewThreadRefresh, String>,
    ) {
        let Some((_, refresh_backend_id)) = self
            .agents_overview
            .active_refresh
            .take_if(|(id, _)| *id == request_id)
        else {
            return;
        };
        self.agents_overview.refresh_show_more = false;
        self.agents_overview.active_refresh_thread_ids.clear();
        self.agents_overview.refresh_task = None;
        let refill_succeeded = result
            .as_ref()
            .is_ok_and(|refresh| refresh.recent_seed_complete);
        self.agents_overview.active_refresh_recent = false;
        if !refill_succeeded {
            self.agents_overview
                .refresh_failed_backends
                .insert(refresh_backend_id);
        } else if result
            .as_ref()
            .is_ok_and(|refresh| refresh.discovery.is_some())
        {
            self.agents_overview
                .refresh_failed_backends
                .remove(&refresh_backend_id);
        }
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.finish_loading();
            state.refresh_failed = !self.agents_overview.refresh_failed_backends.is_empty();
        }
        match result {
            Ok(mut refresh) => {
                for id in refresh.cleared_unread {
                    self.threads.overview.unread.remove(&id);
                }
                if let Some(mut pins) = refresh.pinned_thread_ids {
                    if let SharedPins::Listed(ids) = pins.shared {
                        let mut seen = HashSet::new();
                        let ids = ids
                            .into_iter()
                            .filter(|id| {
                                self.backend_registry.observe(refresh_backend_id, *id)
                                    && seen.insert(*id)
                            })
                            .inspect(|&id| {
                                self.threads.overview.established_tasks.insert(id);
                                self.threads
                                    .overview
                                    .retain_listed_startup(refresh_backend_id, id)
                            })
                            .collect();
                        pins.shared = SharedPins::Listed(ids);
                    }
                    self.agents_overview
                        .pins_by_backend
                        .insert(refresh_backend_id, pins);
                }
                if refresh.recent_seed_complete {
                    self.agents_overview.initialized.insert(refresh_backend_id);
                }
                if let Some(mut discovery) = refresh.discovery {
                    let local = discovery.listed_local_tasks.drain(..);
                    for id in local.chain(discovery.fresh_cloud_page_ids.iter().copied()) {
                        if self.backend_registry.observe(refresh_backend_id, id) {
                            self.threads.overview.established_tasks.insert(id);
                        }
                    }
                    if let Some(id) = discovery.listed_startup.take() {
                        self.threads
                            .overview
                            .retain_listed_startup(refresh_backend_id, id);
                    }
                    // Reconcile missed lifecycle events without overriding newer notifications.
                    let fresh = discovery.fresh_cloud_page_ids.drain(..);
                    let missing = discovery.unavailable_cloud_pins.drain(..);
                    for (id, visible) in fresh
                        .map(|id| (id, true))
                        .chain(missing.map(|id| (id, false)))
                    {
                        if refill_succeeded
                            && self.backend_registry.owner(id) == Some(refresh_backend_id)
                            && !self.threads.overview.is_archiving(&id)
                            && !self
                                .threads
                                .overview
                                .refresh_notifications
                                .contains_key(&id)
                        {
                            if visible {
                                self.threads.overview.removed_threads.remove(&id);
                                self.threads.overview.archived_threads.remove(&id);
                            } else if !self.threads.overview.blank_sessions.contains_key(&id) {
                                // A prewarmed draft is undiscoverable until its first turn.
                                self.remove_agents_overview_thread(id);
                            }
                        }
                    }
                    if !discovery.has_more() {
                        self.agents_overview
                            .refill_by_backend
                            .remove(&refresh_backend_id);
                        self.agents_overview
                            .show_more_backends
                            .remove(&refresh_backend_id);
                    }
                    self.agents_overview
                        .discovery
                        .insert(refresh_backend_id, discovery);
                }
                let retries = &mut self.agents_overview.retry_reads;
                let prior = retries.remove(&refresh_backend_id).unwrap_or_default();
                for (thread_id, thread) in refresh.threads {
                    // A buffered dashboard page may predate the archived search result.
                    if self.threads.overview.removed_threads.contains(&thread_id)
                        || self.threads.overview.archived_threads.contains(&thread_id)
                    {
                        continue;
                    }
                    if let Some((row, ..)) = &thread
                        && (!self.threads.overview.should_retain(thread_id, row)
                            || !self.backend_registry.observe(refresh_backend_id, thread_id))
                    {
                        continue;
                    }
                    if let Some(message) = refresh.last_messages.remove(&thread_id) {
                        self.threads
                            .overview
                            .last_messages
                            .insert(thread_id, message);
                    }
                    if let Some((mut thread, unread, latest_prompt)) = thread {
                        self.threads.overview.search_matches.remove(&thread_id);
                        if unread {
                            self.threads.overview.unread.insert(thread_id);
                        } else {
                            self.threads.overview.unread.remove(&thread_id);
                        }
                        if thread.ephemeral {
                            self.threads.overview.threads.remove(&thread_id);
                            self.threads.overview.last_messages.remove(&thread_id);
                            self.threads.overview.activity.remove(&thread_id);
                            self.threads.overview.usage.remove(&thread_id);
                            continue;
                        }
                        if !self.threads.overview.threads.contains_key(&thread_id)
                            && !self.threads.overview.hidden_threads.contains(&thread_id)
                            && is_overview_root(&thread)
                            && let Some(refill) = self
                                .agents_overview
                                .refill_by_backend
                                .get_mut(&refresh_backend_id)
                        {
                            *refill = refill.saturating_sub(1);
                        }
                        if thread.history_mode == ThreadHistoryMode::Paginated {
                            self.threads
                                .overview
                                .activity
                                .entry(thread_id)
                                .or_default()
                                .latest_prompt = latest_prompt;
                        }
                        if has_task_content(&thread) {
                            self.threads.overview.established_tasks.insert(thread_id);
                        }
                        thread.turns.clear();
                        self.threads
                            .overview
                            .threads
                            .insert(thread_id, Some(thread));
                    } else {
                        // Retry a missing row once. Other failures wait for a normal refresh.
                        let pending = &mut self.agents_overview.pending_refresh_backends;
                        if self.threads.overview.listed(thread_id).is_none()
                            && !prior.contains(&thread_id)
                            && !pending.contains(&refresh_backend_id)
                        {
                            pending.push_back(refresh_backend_id);
                        }
                        let queue = retries.entry(refresh_backend_id).or_default();
                        queue.insert(thread_id);
                    }
                }
            }
            Err(error) => {
                // Keep a failed initial seed available for Show more to retry from the start.
                self.agents_overview
                    .discovery
                    .entry(refresh_backend_id)
                    .or_default();
                tracing::warn!(%error, "failed to refresh agents overview");
            }
        }
        for notifications in
            std::mem::take(&mut self.threads.overview.refresh_notifications).into_values()
        {
            for notification in notifications {
                // Replaying these live events could undo a later archive or restore.
                if let ServerNotification::ThreadArchived(_)
                | ServerNotification::ThreadUnarchived(_) = notification
                {
                    continue;
                }
                if let ServerNotification::ThreadReverted(reverted) = &notification
                    && let Ok(thread_id) = ThreadId::from_string(&reverted.thread_id)
                {
                    // Discard stale read results without clearing activity received after the revert.
                    if self
                        .threads
                        .overview
                        .threads
                        .get(&thread_id)
                        .and_then(Option::as_ref)
                        .is_some_and(|thread| thread.history_mode == ThreadHistoryMode::Paginated)
                        && let Some(activity) = self.threads.overview.activity.get_mut(&thread_id)
                    {
                        activity.latest_prompt = None;
                    }
                    self.threads.overview.last_messages.remove(&thread_id);
                    if let Some(usage) = self.threads.overview.usage.get_mut(&thread_id) {
                        usage.tokens = None;
                    }
                    continue;
                }
                self.track_agents_overview_notification(&notification);
            }
        }
        let overview = &mut self.agents_overview;
        overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_more = overview.has_more(&self.backend_registry);
        if refill_succeeded {
            for (&owner, discovery) in &overview.discovery {
                if discovery.has_more()
                    && (overview.refill_count(owner) > 0
                        || overview.show_more_backends.contains(&owner))
                    && !overview.pending_refresh_backends.contains(&owner)
                {
                    overview.pending_refresh_backends.push_back(owner);
                }
            }
        }
        self.drain_agents_overview_refresh_queue();
        self.repaint_agents_overview();
    }

    pub(super) fn drain_agents_overview_refresh_queue(&mut self) {
        if self.agents_overview.active_refresh.is_some() {
            return;
        }
        let visible = self.overview_selected_index().is_some();
        if let Some((backend_id, handle)) = self
            .agents_overview
            .pending_refresh_backends
            .iter()
            .copied()
            .filter(|&backend_id| {
                (!self.reconnect.offline || self.selected_backend_id() != backend_id)
                    && !self.agents_overview.cloud_rows.sign_in_required(backend_id)
                    && (visible || !self.agents_overview.initialized.contains(&backend_id))
            })
            .find_map(|backend_id| {
                self.backend_registry
                    .request_handle(backend_id)
                    .map(|handle| (backend_id, handle))
            })
        {
            self.start_agents_overview_refresh_for_backend(backend_id, handle);
        }
    }

    pub(super) fn reset_agents_overview_discovery(&mut self, backend_id: BackendId) {
        let selected = self.selected_backend_id();
        let overview = &mut self.agents_overview;
        overview.cloud_previews.clear();
        overview.cloud_rows.clear_previews();
        if let Some(opening) = &mut overview.cloud_open {
            opening.preview = None;
        }
        overview.initialized.remove(&backend_id);
        overview.discovery.remove(&backend_id);
        overview.cloud_inventory_dirty.remove(&backend_id);
        let retained = &mut self.threads.overview;
        retained.removed_threads.retain(|id| {
            retained.unused_startup_thread == Some((backend_id, *id))
                || self.backend_registry.owner(*id) != Some(backend_id)
        });
        self.threads
            .overview
            .archived_threads
            .retain(|id| self.backend_registry.owner(*id) != Some(backend_id));
        if selected == backend_id {
            // A notification gap invalidates both the archive markers and any buffered pages.
            self.threads.overview.search_matches.clear();
            self.threads.overview.archived_pins.clear();
            overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .restart_history_search();
        }
        overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_more = overview.has_more(&self.backend_registry);
    }

    pub(super) fn cancel_agents_overview_refresh(
        &mut self,
        backend_id: BackendId,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let overview = &mut self.agents_overview;
        if overview.cloud_open.is_none() {
            overview.cloud_previews.clear();
        }

        let mut canceled = None;
        if overview
            .active_refresh
            .is_some_and(|(_, owner)| owner == backend_id)
        {
            canceled = overview.refresh_task.take();
            if let Some(task) = &canceled {
                task.abort();
            }
            overview.active_refresh = None;
            self.threads.overview.refresh_notifications.clear();
            if std::mem::take(&mut overview.refresh_show_more) {
                overview.show_more_backends.insert(backend_id);
            }
            if std::mem::take(&mut overview.active_refresh_recent) {
                overview.refresh_recent_backends.insert(backend_id);
            }
            let removed_threads = &self.threads.overview.removed_threads;
            self.threads.overview.refresh_thread_ids.extend(
                overview
                    .active_refresh_thread_ids
                    .drain()
                    .filter(|id| !removed_threads.contains(id)),
            );
            overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish_loading();
        }
        overview
            .pending_refresh_backends
            .retain(|id| *id != backend_id);
        if self.backend_registry.request_handle(backend_id).is_none() {
            overview.refresh_recent_backends.remove(&backend_id);
            overview.cloud_inventory_dirty.remove(&backend_id);
            overview.refresh_failed_backends.remove(&backend_id);
        }
        self.drain_agents_overview_refresh_queue();
        {
            let mut state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.has_more = self.agents_overview.has_more(&self.backend_registry);
            state.refresh_failed = !self.agents_overview.refresh_failed_backends.is_empty();
        }
        self.repaint_agents_overview();
        canceled
    }

    pub(super) fn repaint_agents_overview(&mut self) {
        // Search and device membership can arrive in either order.
        if !self.threads.overview.search_matches.is_empty() {
            for (&owner, pins) in &self.agents_overview.pins_by_backend {
                for &id in pins.saved() {
                    if self.visible_device_pin(owner, id) {
                        self.threads.overview.retain_search_match(id);
                    }
                }
            }
        }
        let Some(selected) = self.overview_selected_index() else {
            return;
        };
        let previous_thread_id = self
            .agents_overview
            .visible_thread_ids
            .get(selected)
            .copied();
        let selected_thread_id = self
            .agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rename_target
            .filter(|id| {
                self.threads.overview.threads.contains_key(id)
                    && !self.threads.overview.hidden_threads.contains(id)
            })
            .or(self.agents_overview.selection_after_removal.take())
            .or(previous_thread_id);
        let threads = self
            .threads
            .overview
            .threads
            .values()
            .flatten()
            .cloned()
            .collect();
        let view = self.agents_overview_view(threads, selected_thread_id);
        let matches = &mut self.threads.overview.search_matches;
        if !matches.is_empty() {
            let pending = &self.threads.overview.pending_archives;
            let visible: HashSet<_> = view
                .visible_indices()
                .into_iter()
                .map(|i| view.rows[i].thread_id)
                .collect();
            matches.retain(|id, _| {
                visible.contains(id)
                    || self
                        .backend_registry
                        .owner(*id)
                        .is_some_and(|owner| self.threads.renames.contains_key(&owner.thread(*id)))
                    || self.threads.overview.hidden_threads.contains(id)
                    || pending.values().any(|job| job.protects(id))
            });
        }
        view.load_search_matches(/*additional*/ 0);
        self.agents_overview.visible_thread_ids = view.thread_ids();
        let next_thread_id = view
            .selected_index()
            .and_then(|index| self.agents_overview.visible_thread_ids.get(index).copied());
        if let Ok(mut state) = self.agents_overview.view_state.lock()
            && let Some(search) = &mut state.history
        {
            let following = search.initial_selection == selected_thread_id;
            search.initial_selection = next_thread_id.filter(|_| following && search.loading);
        }
        if (previous_thread_id.is_none() || previous_thread_id != next_thread_id)
            && self.agents_overview_has_focus()
        {
            self.cancel_pending_key_chord();
        }
        if let Ok(mut state) = self.agents_overview.view_state.lock()
            && state
                .rename_target
                .is_some_and(|id| !self.agents_overview.visible_thread_ids.contains(&id))
        {
            self.thread_views
                .current_mut()
                .chat_widget
                .add_info_message(
                    format!(
                        "The rename target disappeared. Unsubmitted title: {}",
                        state.input.text()
                    ),
                    /*hint*/ None,
                );
            state.rename_target = None;
            state.input.set_text_clearing_elements("");
        }
        if self.agents_overview.workspace.is_open() {
            self.agents_overview.workspace.replace_view(view);
            self.chat_widget.request_redraw();
        } else {
            self.chat_widget
                .replace_bottom_pane_view_if_present(AGENTS_OVERVIEW_VIEW_ID, Box::new(view));
        }
    }

    pub(super) fn has_overview_draft(&self) -> bool {
        self.chat_widget.has_unsent_input() || self.chat_widget.has_pending_submission()
    }

    pub(super) fn agents_overview_view(
        &self,
        mut threads: Vec<Thread>,
        selected_thread_id: Option<ThreadId>,
    ) -> AgentsOverviewView {
        let edited_name = |thread: &Thread| {
            if self.threads.renames.is_empty() {
                return None;
            }
            let id = ThreadId::from_string(&thread.id).ok()?;
            let (_, edits) = self.threads.renames.get(&self.thread_view_key(id))?;
            edits.value()
        };
        {
            let overview = &self.agents_overview;
            let mut state = overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.vim_enabled = self.chat_widget.composer_is_vim_enabled();
            if state
                .history
                .as_ref()
                .is_some_and(|search| search.id == overview.search_id)
            {
                let query = state.search.to_lowercase();
                threads.extend(
                    self.threads
                        .overview
                        .search_matches
                        .values()
                        .filter(|thread| {
                            super::agents_overview_discovery::matches_query(thread, &query)
                                || edited_name(thread).is_some()
                        })
                        .cloned(),
                );
            } else if let Some(target) = state
                .rename_target
                .and_then(|id| self.threads.overview.search_matches.get(&id))
            {
                threads.push(target.clone());
            }
        }
        threads.retain(|thread| {
            is_visible_in_agents_overview(thread)
                && !ThreadId::from_string(&thread.id)
                    .is_ok_and(|id| self.threads.overview.is_archiving(&id))
        });
        for thread in &mut threads {
            if let Some(name) = edited_name(thread) {
                thread.name = Some(name.clone());
            }
            if thread.parent_thread_id.is_none()
                && let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id, ..
                }) = &thread.source
            {
                thread.parent_thread_id = Some(parent_thread_id.to_string());
            }
        }
        let mut children: HashMap<String, Vec<&Thread>> = HashMap::new();
        for thread in &threads {
            if let Some(parent_thread_id) = &thread.parent_thread_id {
                children
                    .entry(parent_thread_id.clone())
                    .or_default()
                    .push(thread);
            }
        }

        let voice_owner = self.voice_owner_thread_id().map(|id| id.to_string());
        let voice_session = threads
            .iter()
            .find(|thread| Some(&thread.id) == voice_owner.as_ref())
            .map(|thread| &thread.session_id);
        let mut roots = threads
            .iter()
            .filter(|thread| thread.parent_thread_id.is_none())
            .map(|root| (root, agents_overview_group(root, &children)))
            .collect::<Vec<_>>();
        roots.sort_by(|(left, left_group), (right, right_group)| {
            left_group
                .cmp(right_group)
                .then_with(|| right.updated_at.cmp(&left.updated_at))
                .then_with(|| left.id.cmp(&right.id))
        });
        let pins = &self.agents_overview.pins_by_backend;
        let connected: HashSet<_> = self.backend_registry.connected_backends().collect();
        let mut rows = Vec::new();
        for (root, group) in roots {
            let Ok(thread_id) = ThreadId::from_string(&root.id) else {
                continue;
            };
            let overview = &self.threads.overview;
            let key = self.thread_view_key(thread_id);
            let has_draft = if self.current_displayed_thread_id() == Some(thread_id) {
                self.has_overview_draft()
            } else {
                let saved = self.threads.input_states.get(&key);
                overview.draft_tasks.contains(&thread_id)
                    || saved.is_some_and(ThreadInputState::has_unsent_input)
            };
            let visible = has_task_content(root)
                || overview.established_tasks.contains(&thread_id)
                || pins
                    .get(&key.backend_id)
                    .is_some_and(|pins| pins.ids(self, key.backend_id).any(|id| *id == thread_id))
                || has_draft
                || voice_session == Some(&root.session_id)
                || children.contains_key(&root.id)
                || self.side_thread_for_parent(thread_id).is_some();
            if !visible || overview.hidden_threads.contains(&thread_id) {
                continue;
            }
            let owner = self.backend_registry.owner(thread_id);
            let backend_id = owner.unwrap_or_else(|| self.selected_backend_id());
            rows.push(AgentsOverviewRow {
                backend_id: Some(backend_id),
                label_style: self.backend_registry.thread_label_style(backend_id),
                pin_target: owner
                    .filter(|id| {
                        connected.contains(id)
                            && !self.agents_overview.cloud_rows.sign_in_required(*id)
                            && supports_pinning(root, self.backend_registry.is_cloud(*id))
                    })
                    .and_then(|id| pins.get(&id)?.target(thread_id)),
                archived: self.threads.overview.archived_threads.contains(&thread_id)
                    && self
                        .threads
                        .overview
                        .search_matches
                        .contains_key(&thread_id),
                search_id: self
                    .threads
                    .overview
                    .search_matches
                    .contains_key(&thread_id)
                    .then_some(self.agents_overview.search_id),
                unread: self.threads.overview.unread.contains(&thread_id),
                details: self.agents_overview_details(root, &children),
                thread: root.clone(),
                thread_id,
                group,
                is_current: self.root_thread_id() == Some(thread_id),
                has_voice: voice_session == Some(&root.session_id),
            });
        }

        let mut view = AgentsOverviewView::new(
            rows,
            selected_thread_id,
            !crate::uses_remote_workspace_or_environment(
                &self.app_server_target,
                self.environment_manager.as_ref(),
            ),
            self.local_settings.tui.status_line_use_colors,
            self.app_event_tx.clone(),
            self.keymap.clone(),
            Arc::clone(&self.agents_overview.view_state),
        );
        if self.config.features.enabled(Feature::TuiDots) {
            let dots = self.threads.dots.rows();
            if self.chat_widget.has_chatgpt_account() {
                view.dot_notice = match self.threads.dots.directory.discovery {
                    super::dots::Discovery::Loading(_) if dots.is_empty() => {
                        Some("◌ Loading Dots…")
                    }
                    super::dots::Discovery::Failed if dots.is_empty() => Some("Couldn’t load Dots"),
                    super::dots::Discovery::Failed => Some("Couldn’t refresh Dots"),
                    super::dots::Discovery::Idle
                    | super::dots::Discovery::Loading(_)
                    | super::dots::Discovery::Loaded(_) => None,
                };
            }
            view.set_dot_rows(dots, self.overview_selected_index());
        }
        for (rank, &id) in pins
            .iter()
            .flat_map(|(&owner, pins)| pins.ids(self, owner))
            .enumerate()
        {
            view.pinned_thread_ranks.entry(id).or_insert(rank);
        }
        for (rank, id) in self.threads.overview.archived_pins.iter().enumerate() {
            if self.threads.overview.archived_threads.contains(id) {
                view.pinned_thread_ranks.insert(*id, rank);
            }
        }
        view.can_return_to_chat =
            self.pending_startup_thread_start || self.current_displayed_thread_id().is_some();
        view.can_return_to_chat &= !self.archive_blocks_chat();
        view.can_return_to_chat |= self.chat_widget.dot_room.is_some();
        view.pin_action_pending = self.agents_overview.pending_pin_change.is_some();
        view.select_first_ranked_match(selected_thread_id);
        // A covered dock may not paint again after a refresh. Include the final pin order.
        view.update_revealed_threads(&view.visible_indices());
        view
    }

    pub(super) fn finish_selected_search(&mut self, thread_id: ThreadId) {
        let Ok(mut state) = self.agents_overview.view_state.lock() else {
            return;
        };
        if state.selected_search_thread == Some(thread_id) {
            state.finish_search();
            drop(state);
            self.repaint_agents_overview();
        }
    }

    pub(super) fn viewing_overview_thread(&self, thread_id: ThreadId) -> bool {
        self.current_displayed_thread_id() == Some(thread_id)
            && !self.chat_widget.cloud_connection_pending()
            && (!self.thread_unavailable(thread_id) || self.chat_widget.is_read_only_view())
    }

    pub(super) async fn select_agents_overview_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<AppRunControl> {
        // Selecting an already visible chat can just dismiss the overview.
        let viewing_task =
            self.viewing_overview_thread(thread_id) && !self.chat_widget.is_archived_view();
        if let Some(owner) = self.backend_registry.owner(thread_id)
            && (owner != app_server.backend_id()
                || (app_server.thread_params_mode()
                    == crate::app_server_session::ThreadParamsMode::Cloud
                    && !self.chat_widget.fork_in_progress
                    && !viewing_task))
        {
            let Some(thread) = self
                .threads
                .overview
                .threads
                .get(&thread_id)
                .and_then(Option::as_ref)
                .or_else(|| self.threads.overview.search_matches.get(&thread_id))
            else {
                self.add_agents_overview_error(format!(
                    "Agent session {thread_id} is unavailable. Refresh Command Center and try again."
                ));
                return Ok(AppRunControl::Continue);
            };
            let target = SessionTarget {
                backend_id: owner,
                path: thread.path.clone(),
                thread_id,
                cwd: Some(thread.cwd.to_path_buf()),
                history_mode: Some(thread.history_mode),
            };
            // Terminal scrollback needs the full resume history policy.
            if tui.is_owned_screen()
                && self.agents_overview.cloud_rows.manages(owner)
                && self.eligible_cloud_row(owner.thread(thread_id))
            {
                self.app_event_tx
                    .send(AppEvent::FocusCloudTask(CloudTaskFocus {
                        target,
                        close_dock_id: self.docked_selection(thread_id).close_dock_id,
                    }));
                return Ok(AppRunControl::Continue);
            }
            self.paint_docked_task_opening(tui, thread_id)?;
            self.app_event_tx
                .send(AppEvent::ResumeBackendSession(target));
            return Ok(AppRunControl::Continue);
        }
        let result = crate::boxed_future!(self.attach_agents_overview_thread(
            tui, app_server, thread_id, /*started*/ None, /*startup_draft*/ None,
        ))
        .await;
        self.finish_docked_task_opening(tui, thread_id);
        result
    }

    fn redraw_during_task_attach(&mut self, tui: &mut tui::Tui) -> Result<()> {
        if self.agents_overview.workspace.is_open() {
            self.refresh_owned_transcript(tui)
        } else {
            loading::draw(tui).map_err(Into::into)
        }
    }

    async fn attach_agents_overview_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        root_thread_id: ThreadId,
        started: Option<((Config, LocalSettings), AppServerStartedThread)>,
        mut startup_draft: Option<&mut StartupDraftPump>,
    ) -> color_eyre::Result<AppRunControl> {
        if self.windows_sandbox_blocks_thread_switch() {
            return Ok(AppRunControl::Continue);
        }
        let is_new_session = started.is_some();
        // Either side can be stale after a missed archive or restore notification.
        let listed_archive = self
            .threads
            .overview
            .archived_threads
            .contains(&root_thread_id);
        let refresh_archive = self.current_displayed_thread_id() == Some(root_thread_id)
            && (self.chat_widget.is_archived_view() || listed_archive);
        if !refresh_archive && self.viewing_overview_thread(root_thread_id) {
            self.cancel_cloud_inventory_refresh(app_server).await;
            self.finish_selected_search(root_thread_id);
            // Keep the displayed read-only snapshot frozen; R explicitly retries attachment.
            if !self.agents_overview.workspace.is_open()
                && let Ok(mut state) = self.agents_overview.view_state.lock()
            {
                state.completion = Some(crate::bottom_pane::ViewCompletion::Accepted);
            }
            self.chat_widget.pre_draw_tick();
            return Ok(AppRunControl::Continue);
        }
        if self.reject_pending_permission_root_switch() {
            return Ok(AppRunControl::Continue);
        }
        self.cancel_cloud_selection();
        if !is_new_session && self.root_thread_id() != Some(root_thread_id) {
            let key = app_server.backend_id().thread(root_thread_id);
            if let Some(control) = self
                .select_loaded_root(tui, app_server, key, /*from_picker*/ false)
                .await?
            {
                return Ok(control);
            }
        }
        let docked_resume =
            !is_new_session && self.agents_overview.workspace.is_open() && tui.is_owned_screen();
        if docked_resume {
            self.paint_docked_task_opening(tui, root_thread_id)?;
        } else if startup_draft.is_none() && !self.agents_overview.workspace.is_open() {
            loading::draw(tui)?;
        }
        let mut backfill_after_replay = false;
        let mut restored_blank_session = false;
        let mut resumed_mode = None;
        let mut provider_resume_checked = false;
        if self.root_thread_id() != Some(root_thread_id) || refresh_archive {
            let previous_displayed_thread_id = self.current_displayed_thread_id();
            let mut previous_thread_ids =
                Vec::from_iter(self.threads.thread_event_channels.keys().copied());
            previous_thread_ids.extend(
                self.agents()
                    .tracked_thread_ids()
                    .into_iter()
                    .filter(|thread_id| {
                        !self.threads.thread_event_channels.contains_key(thread_id)
                    }),
            );
            let mut previous_running_thread_ids = Vec::new();
            let mut previous_pending_requests = Vec::new();
            for thread_id in &previous_thread_ids {
                if self.threads.side_threads.contains_key(thread_id) {
                    continue;
                }
                if let Some(channel) = self.threads.thread_event_channels.get(thread_id) {
                    let store = channel.store.lock().await;
                    if store.active_turn_id().is_some() {
                        previous_running_thread_ids.push(*thread_id);
                    }
                    if let Some(input_state) = store.input_state.clone() {
                        self.threads
                            .input_states
                            .insert(self.thread_view_key(*thread_id), input_state);
                    }
                    let requests: Vec<_> = store
                        .pending_replay_requests()
                        .into_iter()
                        .filter_map(|request| {
                            self.threads
                                .pending_app_server_requests
                                .buffered_request(request)
                        })
                        .collect();
                    if !requests.is_empty() {
                        previous_pending_requests.push((*thread_id, requests));
                    }
                } else if self
                    .agents()
                    .get(thread_id)
                    .is_some_and(|entry| entry.is_running)
                {
                    previous_running_thread_ids.push(*thread_id);
                }
            }
            if let Some(key) = self.thread_views.current_key()
                && let Some(input_state) = self.chat_widget.capture_thread_input_state()
            {
                self.threads.input_states.insert(key, input_state);
            }

            let thread_read = app_server.thread_read(root_thread_id, /*include_turns*/ false);
            let read_result = match startup_draft.as_deref_mut() {
                Some(draft) => {
                    StartupDraftPump::run_with_optional_draft(Some(draft), tui, thread_read).await
                }
                None => self.wait_for_opening_task(tui, thread_read).await,
            };
            let target_thread = match read_result {
                Ok(thread) => thread,
                Err(error) => {
                    self.add_agents_overview_error(format!(
                        "Agent session {root_thread_id} is unavailable: {error}"
                    ));
                    return Ok(AppRunControl::Continue);
                }
            };
            let unloaded = matches!(
                target_thread.status,
                codex_app_server_protocol::ThreadStatus::NotLoaded
            );
            let (prepared, started) = started.unzip();
            let fresh_start = started
                .as_ref()
                .is_some_and(|thread| thread.session.forked_from_id.is_none());
            let (mut resume_config, mut local_settings) = if let Some(settings) = prepared {
                settings
            } else if unloaded {
                let target_session = SessionTarget {
                    backend_id: app_server.backend_id(),
                    path: target_thread.path.clone(),
                    thread_id: root_thread_id,
                    cwd: Some(target_thread.cwd.to_path_buf()),
                    history_mode: Some(target_thread.history_mode),
                };
                match self
                    .resume_config_for_target(
                        tui,
                        app_server,
                        &target_session,
                        super::resume_preparation::ResumeSource::Active,
                    )
                    .await
                {
                    Ok(config) => config,
                    Err(control) => return Ok(control),
                }
            } else {
                let config_cwd = if self.app_server_target.uses_remote_workspace() {
                    self.config.cwd.to_path_buf()
                } else {
                    target_thread.cwd.to_path_buf()
                };
                match self
                    .rebuild_config_for_resume_or_fallback(
                        config_cwd,
                        (&self.config, &self.local_settings),
                        &self.app_server_target,
                    )
                    .await
                {
                    Ok(config) => config,
                    Err(error) => {
                        self.add_agents_overview_error(format!(
                            "Failed to load task settings: {error}"
                        ));
                        return Ok(AppRunControl::Continue);
                    }
                }
            };
            if !unloaded && started.is_none() {
                match self
                    .confirm_directory_trust(
                        tui,
                        app_server,
                        &mut resume_config,
                        target_thread.cwd.as_path(),
                        crate::onboarding::DirectoryTrustOptions {
                            resumed_thread: Some(&target_thread),
                            ..Default::default()
                        },
                        /*startup_draft*/ None,
                    )
                    .await
                {
                    Ok(Some(reloaded)) => local_settings = reloaded,
                    Ok(None) => {}
                    Err(control) => return Ok(control),
                }
            }
            // Folder selection and trust prompts can replace or clear the current frame.
            if startup_draft.is_none() {
                self.redraw_during_task_attach(tui)?;
            }
            let baseline_approval = resume_config.permissions.approval_policy.value();
            let baseline_reviewer = resume_config.approvals_reviewer;
            let baseline_permissions =
                RuntimePermissionProfileOverride::from_config(&resume_config);
            let resume_model_settings = if unloaded {
                crate::app_server_session::ResumeModelSettings::Navigate
            } else {
                crate::app_server_session::ResumeModelSettings::PreserveExistingThread
            };
            let presentation = if startup_draft.is_some() {
                ThreadAttachPresentation::FreshWithDraft
            } else if started.is_some() {
                ThreadAttachPresentation::Fresh
            } else {
                ThreadAttachPresentation::SessionLineage
            };
            let (resumed, view) = if let Some(started) = started {
                (started, ThreadOpenState::default())
            } else if let Some(blank) = self
                .live_blank_session(tui, app_server, root_thread_id, &target_thread)
                .await
            {
                restored_blank_session = true;
                (blank, ThreadOpenState::default())
            } else {
                match crate::boxed_future!(self.open_thread_for_navigation(
                    tui,
                    app_server,
                    (&resume_config, &local_settings),
                    root_thread_id,
                    resume_model_settings,
                ))
                .await
                {
                    Ok((resumed, view)) => {
                        provider_resume_checked = true;
                        if view.is_interactive() {
                            resumed_mode = Some(resumed.session.collaboration_mode.is_some());
                        }
                        (resumed, view)
                    }
                    Err(error) if error.is::<thread_open::HistoryReadError>() => {
                        tracing::warn!("Failed to load read-only conversation history");
                        self.add_agents_overview_error(
                            "Couldn't load this conversation. Please try again.".to_string(),
                        );
                        return Ok(AppRunControl::Continue);
                    }
                    Err(error) => {
                        self.add_agents_overview_error(format!(
                            "Failed to attach to task: {error}"
                        ));
                        return Ok(AppRunControl::Continue);
                    }
                }
            };
            for (thread_id, requests) in previous_pending_requests {
                self.threads
                    .overview
                    .dispatched_requests
                    .entry(thread_id)
                    .or_default()
                    .extend(requests);
            }
            if !previous_running_thread_ids.is_empty() {
                for thread_id in &previous_thread_ids {
                    if !self.threads.side_threads.contains_key(thread_id) {
                        self.threads
                            .overview
                            .dispatched_requests
                            .entry(*thread_id)
                            .or_default();
                    }
                }
            }
            let detach_current = previous_running_thread_ids.is_empty()
                && !previous_displayed_thread_id
                    .is_some_and(|id| self.threads.overview.blank_sessions.contains_key(&id));
            let destination = app_server.backend_id().thread(root_thread_id);
            let release = self.release_idle_threads(app_server, destination, detach_current);
            match startup_draft.as_deref_mut() {
                Some(draft) => draft.run_until(tui, release).await?,
                None => release.await,
            }
            self.capture_root_for_navigation().await;
            self.local_settings = local_settings;
            self.refresh_server_version_overview_notice(CODEX_CLI_VERSION);
            self.config = resume_config;
            if fresh_start {
                self.prepare_fresh_permission_overrides(/*preset*/ None);
            } else if view.is_interactive() {
                self.clear_runtime_permission_overrides();
            } else {
                self.retain_explicit_permission_overrides();
            }
            tui.set_notification_settings(
                self.local_settings.tui.notification_settings.method,
                self.local_settings.tui.notification_settings.condition,
            );
            self.file_search
                .update_search_dir(self.config.cwd.to_path_buf());
            if let Err(error) =
                crate::boxed_future!(self.replace_chat_widget_with_app_server_thread(
                    tui,
                    resumed,
                    presentation,
                    /*initial_user_message*/ None,
                ))
                .await
            {
                self.add_agents_overview_error(format!("Failed to attach to task: {error}"));
                return Ok(AppRunControl::Continue);
            }
            if !is_new_session && !restored_blank_session {
                self.threads.overview.blank_sessions.remove(&root_thread_id);
            }
            view.apply(self, root_thread_id);
            // The dock keeps the outgoing frame until replay has populated the destination.
            if startup_draft.is_none() && !docked_resume {
                self.redraw_during_task_attach(tui)?;
            }
            let mut destination_config = self.chat_widget.config_ref().clone();
            if self.app_server_target.uses_remote_workspace() {
                destination_config.cwd.clone_from(&self.config.cwd);
                destination_config
                    .workspace_roots
                    .clone_from(&self.config.workspace_roots);
                destination_config
                    .permissions
                    .set_workspace_roots(self.config.permissions.workspace_roots().to_vec());
            }
            self.config = destination_config;
            // A blank task uses the thread/start summary as its baseline unless
            // the server confirmed a deliberate picker choice.
            let selected = self
                .threads
                .overview
                .selected_permission_profiles
                .get(&root_thread_id);
            let active = self.config.permissions.active_permission_profile();
            let picked = active.is_some_and(|p| selected == Some(&p.id));
            if view.is_interactive() && (picked || !fresh_start) {
                let approval = self.config.permissions.approval_policy.value();
                if self
                    .runtime_approval_policy_override
                    .is_none_or(|policy| policy.policy().to_core() != approval)
                {
                    self.runtime_approval_policy_override = (approval != baseline_approval)
                        .then_some(RuntimeApprovalPolicyOverride::Restored(approval.into()));
                }
                if (picked || !restored_blank_session)
                    && self
                        .runtime_permission_profile_override
                        .as_ref()
                        .is_none_or(|profile| !profile.matches_config(&self.config))
                {
                    self.runtime_permission_profile_override = (!baseline_permissions
                        .matches_config(&self.config)
                        || baseline_reviewer != self.config.approvals_reviewer)
                        .then(|| {
                            RuntimePermissionProfileOverride::from_restored_config(&self.config)
                        });
                }
            }
            // A new session has no descendants. Scanning every loaded thread here
            // adds a serial round trip per agent before the composer can render.
            if !is_new_session {
                if docked_resume {
                    backfill_after_replay = true;
                } else if !self
                    .backfill_loaded_subagent_threads(app_server)
                    .await
                    .completed
                {
                    self.backfill_loaded_subagent_threads(app_server).await;
                }
            }
            for thread_id in previous_thread_ids {
                if previous_running_thread_ids.is_empty()
                    && thread_id != root_thread_id
                    && !self.threads.side_threads.contains_key(&thread_id)
                    && self.voice_owner_thread_id() != Some(thread_id)
                    && Some(thread_id) != previous_displayed_thread_id
                    && !self
                        .threads
                        .overview
                        .blank_sessions
                        .contains_key(&thread_id)
                    && let Err(error) = StartupDraftPump::run_with_optional_draft(
                        startup_draft.as_deref_mut(),
                        tui,
                        self.unsubscribe_idle_thread(app_server, thread_id),
                    )
                    .await
                {
                    tracing::warn!(%thread_id, %error, "failed to unsubscribe previous agent thread");
                }
            }
        }

        if !self.viewing_overview_thread(root_thread_id) {
            crate::boxed_future!(self.select_agent_thread(tui, app_server, root_thread_id)).await?;
        }
        if self.current_displayed_thread_id() == Some(root_thread_id) {
            self.finish_selected_search(root_thread_id);
            self.remember_attached_host_project(app_server);
        }
        let read_only = self.chat_widget.is_read_only_view();
        if !read_only {
            self.replay_agents_overview_requests(app_server, root_thread_id)
                .await;
        }
        if self.current_displayed_thread_id() == Some(root_thread_id)
            && let Some(mut input_state) = self
                .threads
                .input_states
                .remove(&self.thread_view_key(root_thread_id))
        {
            // A fresh server result supersedes the saved rejection, but not the draft.
            if provider_resume_checked {
                input_state.provider_error = None;
            }
            if let Some(has_resumed_mode) = resumed_mode {
                self.chat_widget
                    .update_input_collaboration_mode(&mut input_state, has_resumed_mode);
            }
            // A saved draft includes model settings, so apply newer server settings after it.
            let pending_settings = restored_blank_session
                .then(|| input_state.pending_thread_settings.take())
                .flatten();
            self.restore_session_draft(root_thread_id, input_state, pending_settings)
                .await;
        }
        if !read_only && !is_new_session && !self.chat_widget.fork_in_progress {
            self.resume_welcome(app_server, root_thread_id).await;
            self.maybe_prompt_resume_paused_goal_after_resume(app_server, root_thread_id)
                .await;
        }

        if backfill_after_replay {
            self.app_event_tx.send(AppEvent::BackfillResumedSubagents {
                thread_id: root_thread_id,
                backend_id: app_server.backend_id(),
            });
        }
        Ok(AppRunControl::Continue)
    }

    pub(super) async fn restore_session_draft(
        &mut self,
        thread_id: ThreadId,
        mut input: ThreadInputState,
        pending_settings: Option<codex_app_server_protocol::ThreadSettingsUpdatedNotification>,
    ) {
        let preserve_in_flight_turn = !self.chat_widget.is_read_only_view()
            && self.active_turn_id_for_thread(thread_id).await.is_some();
        let confirmed = self
            .reconcile_saved_session_input(thread_id, &mut input)
            .await;
        if input.reconnect_pending {
            self.chat_widget
                .restore_reconnected_input(Some(input), &confirmed);
        } else {
            // Missing receipts must not turn a previously submitted steer into unsent input.
            input.reconnect_pending |= !preserve_in_flight_turn && !input.pending_steers.is_empty();
            self.chat_widget.restore_thread_input_state(
                Some(input),
                ThreadInputStateRestoreMode {
                    preserve_in_flight_turn,
                },
            );
        }
        if let Some(settings) = pending_settings {
            self.chat_widget.on_thread_settings_updated(settings);
        }
        if !preserve_in_flight_turn {
            self.chat_widget.maybe_send_next_queued_input();
        }
    }

    pub(super) async fn replay_agents_overview_requests(
        &mut self,
        app_server: &AppServerSession,
        root_thread_id: ThreadId,
    ) {
        self.restore_parked_agents(app_server.backend_id().thread(root_thread_id));
        let agents = self.threads.agents.get(self.task_root);
        let requests = self
            .threads
            .overview
            .dispatched_requests
            .extract_if(|id, _| *id == root_thread_id || agents.get(id).is_some())
            .flat_map(|(_, requests)| requests)
            .collect::<Vec<_>>();
        for request in requests {
            self.handle_server_request_event(app_server, request, /*source_config*/ None)
                .await;
        }
    }

    async fn agents_overview_session_config(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: Option<PathBuf>,
        mut startup_draft: Option<&mut StartupDraftPump>,
    ) -> Option<(
        Config,
        LocalSettings,
        Option<PathBuf>,
        crate::app_server_session::StartupLaunchChoices,
    )> {
        if self.chat_widget.thread_id().is_some_and(|thread_id| {
            self.threads
                .pending_server_profiles
                .contains_key(&thread_id)
        }) {
            self.add_agents_overview_error(
                "Wait for permissions to update before starting a session.".into(),
            );
            return None;
        }
        let (local_cwd, remote_cwd) = if app_server.uses_remote_workspace() {
            (self.config.cwd.to_path_buf(), cwd)
        } else {
            (
                cwd.unwrap_or_else(|| self.chat_widget.session_cwd().to_path_buf()),
                None,
            )
        };
        let mut config = match StartupDraftPump::run_with_optional_draft(
            startup_draft.as_deref_mut(),
            tui,
            self.rebuild_config_for_cwd(local_cwd),
        )
        .await
        {
            Ok(config) => config,
            Err(error) => {
                self.add_agents_overview_error(format!("Failed to load project settings: {error}"));
                return None;
            }
        };
        let trust_cwd = config.cwd.to_path_buf();
        let refreshed = self
            .confirm_directory_trust(
                tui,
                app_server,
                &mut config,
                &trust_cwd,
                crate::onboarding::DirectoryTrustOptions::default(),
                startup_draft.as_deref_mut(),
            )
            .await
            .ok()?;
        if let Some(profile) = self.runtime_permission_profile_override.as_ref()
            && profile.turn_override != RuntimePermissionProfileTurnOverride::Preserve
            && match &profile.active_permission_profile {
                Some(active) => {
                    !active.id.starts_with(':')
                        && self.chat_widget.thread_id().is_none_or(|thread_id| {
                            self.threads
                                .overview
                                .selected_permission_profiles
                                .get(&thread_id)
                                != Some(&active.id)
                        })
                }
                None => {
                    profile.turn_override == RuntimePermissionProfileTurnOverride::DirectoryGuard
                }
            }
            && (!profile.matches_config(&config)
                || config.permissions.profile_workspace_roots()
                    != self.config.permissions.profile_workspace_roots())
        {
            self.add_agents_overview_error(
                "Permission profile has different settings.".to_string(),
            );
            return None;
        }
        let defaults_cwd = match app_server.thread_params_mode() {
            crate::app_server_session::ThreadParamsMode::Embedded => config.cwd.as_path(),
            crate::app_server_session::ThreadParamsMode::Remote
            | crate::app_server_session::ThreadParamsMode::Cloud => remote_cwd
                .as_deref()
                .or_else(|| app_server.remote_cwd_override())
                .unwrap_or(Path::new(".")),
        }
        .to_path_buf();
        let local_settings = match refreshed {
            Some(settings) => settings,
            None => match self.local_settings.reloaded(&config.config_layer_stack) {
                Ok(settings) => settings,
                Err(error) => {
                    self.add_agents_overview_error(format!(
                        "Failed to load project settings: {error}"
                    ));
                    return None;
                }
            },
        };
        if let Some(draft) = startup_draft.as_deref_mut() {
            draft.apply_settings(&local_settings, config.cwd.as_path());
        }
        if let Err(error) = self.ensure_provider_save_complete(app_server) {
            self.add_agents_overview_error(error.to_string());
            return None;
        }
        let mut projectless = crate::projectless::AppliedDefaults::default();
        let defaults = match StartupDraftPump::run_with_optional_draft(
            startup_draft.as_deref_mut(),
            tui,
            crate::config_update::read_effective_config_if_supported(
                app_server.request_handle(),
                &defaults_cwd,
            ),
        )
        .await
        {
            Ok(Some(defaults)) => {
                projectless = crate::projectless::apply_defaults(
                    &mut config,
                    &self.harness_overrides,
                    app_server,
                    &self.environment_manager,
                    &defaults,
                );
                Some(defaults)
            }
            Ok(None) => None,
            Err(error) => {
                self.add_agents_overview_error(format!(
                    "Failed to load new session settings: {error}"
                ));
                return None;
            }
        };
        let mut choices = match StartupDraftPump::run_with_optional_draft(
            startup_draft,
            tui,
            self.new_session_execution(&mut config, app_server, &local_settings, defaults.as_ref()),
        )
        .await
        {
            Ok(choices) => choices,
            Err(error) => {
                self.add_agents_overview_error(error.to_string());
                return None;
            }
        };
        super::new_session::apply_new_session_permissions(
            &mut choices,
            projectless,
            &self.runtime_overrides(),
        );
        Some((config, local_settings, remote_cwd, choices))
    }

    pub(super) async fn stop_agents_overview_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let active_turn_id = match self.active_turn_id_for_thread(thread_id).await {
            Some(turn_id) => Some(turn_id),
            None => match async {
                let thread = app_server
                    .thread_read(thread_id, /*include_turns*/ false)
                    .await?;
                let turns = match thread.history_mode {
                    ThreadHistoryMode::Paginated if app_server.supports_paginated_history() => {
                        app_server
                            .thread_turns_page(
                                thread_id,
                                /*cursor*/ None,
                                crate::app_server_session::INITIAL_HISTORY_TURN_LIMIT,
                            )
                            .await?
                            .data
                    }
                    ThreadHistoryMode::Legacy | ThreadHistoryMode::Paginated => {
                        app_server
                            .thread_read(thread_id, /*include_turns*/ true)
                            .await?
                            .turns
                    }
                };
                Ok::<_, color_eyre::Report>(
                    turns
                        .into_iter()
                        .find(|turn| turn.status == TurnStatus::InProgress)
                        .map(|turn| turn.id),
                )
            }
            .await
            {
                Ok(turn_id) => turn_id,
                Err(error) => {
                    self.add_agents_overview_error(format!(
                        "Failed to stop background task: {error}"
                    ));
                    self.refresh_agents_overview_threads(app_server);
                    return;
                }
            },
        };
        let Some(turn_id) = active_turn_id else {
            return;
        };
        if let Err(error) = app_server.turn_interrupt(thread_id, turn_id).await {
            self.add_agents_overview_error(format!("Failed to stop background task: {error}"));
            self.refresh_agents_overview_threads(app_server);
        }
    }
}

#[cfg(test)]
#[path = "agents_overview_tests.rs"]
pub(super) mod tests;

fn agents_overview_group(
    thread: &Thread,
    children: &HashMap<String, Vec<&Thread>>,
) -> AgentsOverviewGroup {
    children
        .get(&thread.id)
        .into_iter()
        .flatten()
        .fold(AgentsOverviewGroup::for_thread(thread), |group, child| {
            group.min(agents_overview_group(child, children))
        })
}
