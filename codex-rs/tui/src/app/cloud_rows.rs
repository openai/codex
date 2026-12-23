//! Maintain read-only Cloud subscriptions for tasks revealed in Command Center.

use super::app_server_event_targets::ServerNotificationThreadTarget::Thread;
use super::app_server_event_targets::server_notification_thread_target;
use super::backend_sessions::BackendSessions;
use super::resume_preparation::BackendSettings;
use super::*;
use crate::app_server_session::AttachmentMetadata;
use crate::app_server_session::PreparedNavigation;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::reactive::OrderedStarts;
use crate::reactive::Task;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::CloudRecoverySignInChanged;
use codex_app_server_client::CloudRequestHandle;
use codex_app_server_protocol::AccountUpdateReason;
use codex_app_server_protocol::ThreadStatus::Idle;
use std::task::Poll;
use tokio::sync::OnceCell;

mod selection;

// Include the pending editor through retries. Leave HTTP/2 capacity for history.
const MAX_SUBSCRIBED_THREADS: usize = 128;

// Each preload can fetch turns and items in parallel alongside its live stream.
// Leave room for foreground requests. Explicit opens bypass this limit.
const CONCURRENT_PRELOADS: usize = 32;

#[derive(Default)]
pub(super) struct CloudRows {
    /// Only a Command Center handoff can defer an outgoing unsubscribe.
    pub(super) switching: std::sync::Weak<()>,
    // Resetting the bound connection revokes every editor's unsent confirmation.
    login: Arc<()>,
    owner: Option<BackendId>,
    // An explicit rejection also invalidates in-flight login checks on this connection.
    login_revoked: CancellationToken,
    manual: HashSet<ThreadKey>,
    wanted: Vec<ThreadKey>,
    // Selection and cancellation can both leave a stream parked until the worker releases it.
    reserved: HashSet<ThreadKey>,
    capacity_check: Option<ThreadKey>,
    handle: Option<CloudRequestHandle>,
    rows: HashMap<ThreadKey, Row>,
    bootstrap: Arc<OnceCell<AppServerBootstrap>>,
    opens: OrderedStarts,
}

#[derive(Default)]
struct Row {
    work: Option<Task<Result<Progress>>>,
    cache: Option<Box<Cached>>,
    preview: Option<Box<super::cloud_open::CloudOpen>>,
    listed_name: Option<String>, // Last inventory title, independent of live renames.
    rename: Option<Option<String>>, // Some(None) removes the title.
    selection: Option<selection::Admission>,
    retry: Duration,
    retry_at: Option<Instant>,
}

impl Row {
    fn cancel_selection(&mut self) {
        if self.selection.take().is_some() {
            self.work = None;
        }
    }

    fn retry(&mut self) {
        let retry = (self.retry * 2).clamp(Duration::from_secs(1), Duration::from_secs(30));
        *self = Self::default();
        self.retry = retry;
        self.retry_at = Some(Instant::now() + retry);
    }
}

pub(super) struct Cached {
    store: ThreadEventStore,
    metadata: AttachmentMetadata,
    blocks_direct_input: bool,
}

pub(super) enum Progress {
    Prepared(Box<Cached>, CloudRequestHandle),
    Loaded(Vec<String>),
    Committed,
    Selected,
}

impl CloudRows {
    pub(super) fn manages(&self, owner: BackendId) -> bool {
        self.owner == Some(owner) && (self.handle.is_some() || self.login_revoked.is_cancelled())
    }

    pub(super) fn sign_in_required(&self, owner: BackendId) -> bool {
        self.owner == Some(owner) && self.login_revoked.is_cancelled()
    }

    pub(super) fn login_revocation(&self, owner: BackendId) -> Option<CancellationToken> {
        (self.owner == Some(owner)).then(|| self.login_revoked.clone())
    }

    pub(super) fn require_sign_in(&mut self, owner: BackendId) {
        // Simply closing subscriptions on exit must still let confirmed archives finish.
        let revoked = self.login_revoked.clone();
        revoked.cancel();
        self.reset();
        self.owner = Some(owner);
        self.login_revoked = revoked;
    }

    fn check_access(&mut self, owner: BackendId) -> Result<(), &'static str> {
        if self.login_revoked.is_cancelled() {
            return Err("Cloud sign-in changed. Sign in again and reopen Codex.");
        }
        let handle = self.handle.as_ref();
        if handle.is_some_and(CloudRequestHandle::model_catalog_is_current) {
            return Ok(());
        }
        self.reset();
        self.owner = Some(owner);
        Err("Cloud connection changed. Reopen Codex to continue.")
    }

    pub(super) fn contains(&self, key: ThreadKey) -> bool {
        self.wanted.contains(&key)
    }

    pub(super) fn preparing(&self, key: ThreadKey) -> bool {
        self.rows.contains_key(&key)
    }

    pub(super) fn needs_preview(&self, key: ThreadKey) -> bool {
        let row = self.rows.get(&key);
        row.is_some_and(|row| {
            row.selection.is_none() && row.cache.is_none() && row.preview.is_none()
        })
    }

    pub(super) fn preview(&mut self, key: ThreadKey) -> Option<&mut super::cloud_open::CloudOpen> {
        if !self.handle.as_ref()?.model_catalog_is_current() {
            self.clear_previews();
        }
        self.rows.get_mut(&key)?.preview.as_deref_mut()
    }

    pub(super) fn clear_previews(&mut self) {
        for row in self.rows.values_mut() {
            row.preview = None;
        }
    }

    pub(super) fn reset(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.set_visible_threads(Default::default());
        }
        *self = Self::default();
    }

    /// Keep tasks across select! calls. Dropping a row cancels its scoped
    /// request and makes late results ineligible, even after A -> B -> A.
    pub(super) async fn next(&mut self) -> (ThreadKey, Result<Progress>) {
        std::future::poll_fn(|cx| {
            for key in &self.wanted {
                if let Some(row) = self.rows.get_mut(key)
                    && let Some(work) = &mut row.work
                    && let Poll::Ready(result) = work.poll_result(cx)
                {
                    row.work = None;
                    return Poll::Ready((*key, result));
                }
            }
            Poll::Pending
        })
        .await
    }
}

impl App {
    /// A competing navigation can replace the attachment, and the saved login
    /// can change while a modal owns input. Revoke only write access, even if
    /// the worker already buffered success. Keep read-only preloads and history.
    pub(super) fn cancel_cloud_selection(&mut self) {
        for row in self.agents_overview.cloud_rows.rows.values_mut() {
            row.cancel_selection();
        }
    }

    pub(super) fn cancel_archived_cloud_send(&mut self, key: ThreadKey) {
        if let Some(view) = self.thread_views.get_mut(key)
            && view.chat_widget.has_cloud_task_submission()
        {
            view.chat_widget.cancel_startup_submission();
        }
    }

    fn check_cloud_access(&mut self, owner: BackendId) -> Result<(), &'static str> {
        self.agents_overview
            .cloud_rows
            .check_access(owner)
            .inspect_err(|_| self.cloud_account_access_lost(owner))
    }

    pub(super) fn observe_cloud_row(&mut self, owner: BackendId, event: &AppServerEvent) {
        // A transport interruption only affects its own previews. A login change is shared.
        let reset = match event {
            AppServerEvent::Disconnected { .. } | AppServerEvent::Lagged { .. } => {
                self.cloud_connection_lost(owner);
                true
            }
            AppServerEvent::ServerNotification(n)
            | AppServerEvent::CloudInventoryChanged(Some(n))
                if matches!(n.as_ref(), ServerNotification::AccountUpdated(update)
                    if update.reason != Some(AccountUpdateReason::WorkspaceRoutingReady)) =>
            {
                self.cloud_account_access_lost(owner);
                true
            }
            _ => false,
        };
        let rows = &mut self.agents_overview.cloud_rows;
        if rows.owner != Some(owner) || rows.login_revoked.is_cancelled() {
            return;
        }
        if reset {
            return rows.reset();
        }
        let notification = match event {
            AppServerEvent::ThreadStreamDisconnected(error) => {
                let Ok(id) = ThreadId::from_string(&error.thread_id) else {
                    return;
                };
                let key = owner.thread(id);
                rows.capacity_check = None;
                if let Some(row) = rows.rows.get_mut(&key) {
                    let focused = self.thread_views.current_key() == Some(key);
                    let chat = &self.thread_views.current().chat_widget;
                    if error.will_retry || !focused || !chat.cloud_connection_pending() {
                        return row.retry();
                    }
                    rows.manual.insert(key);
                    rows.rows.remove(&key);
                    self.prompt_cloud_retry(key);
                }
                return;
            }
            AppServerEvent::ServerNotification(n)
            | AppServerEvent::CloudInventoryChanged(Some(n)) => n,
            _ => return,
        };
        let Thread(id) = server_notification_thread_target(notification) else {
            return;
        };
        let key = owner.thread(id);
        if matches!(notification.as_ref(), ServerNotification::ThreadArchived(_)) {
            rows.capacity_check = None;
            self.cancel_archived_cloud_send(key);
        }
        let rows = &mut self.agents_overview.cloud_rows;
        if matches!(notification.as_ref(), ServerNotification::ThreadClosed(_)) {
            rows.capacity_check = None;
        }
        let Some(row) = rows.rows.get_mut(&key) else {
            return;
        };
        let cache = row.cache.as_ref();
        let busy = cache.is_some_and(|c| c.store.active_turn_id().is_some());
        match notification.as_ref() {
            ServerNotification::ThreadNameUpdated(n) => row.rename = Some(n.thread_name.clone()),
            ServerNotification::ThreadClosed(_) => row.retry(),
            ServerNotification::ThreadStatusChanged(n) if n.status == Idle && busy => row.retry(),
            ServerNotification::ThreadArchived(_)
            | ServerNotification::ThreadDeleted(_)
            | ServerNotification::ThreadSettingsUpdated(_)
            | ServerNotification::ThreadReverted(_)
            | ServerNotification::ThreadProjectUpdated(_)
            | ServerNotification::ThreadAttachmentUpdated(_) => {
                rows.rows.remove(&key);
            }
            _ if matches!(event, AppServerEvent::ServerNotification(_)) => {
                let Some(cache) = &mut row.cache else { return };
                let mut notification = notification.as_ref().clone();
                if !cache.store.repeats_cloud_history(&mut notification) {
                    cache.store.push_notification(notification);
                }
                if cache.store.buffer_truncated {
                    rows.rows.remove(&key);
                }
            }
            _ => {}
        }
    }

    fn cloud_settings(&self, backends: &BackendSessions, id: BackendId) -> Option<BackendSettings> {
        (id == self.selected_backend_id())
            .then(|| self.backend_settings())
            .or_else(|| backends.settings.get(&id).cloned())
            .filter(|settings| settings.target == AppServerTarget::Cloud)
    }

    pub(super) fn eligible_cloud_row(&self, key: ThreadKey) -> bool {
        let id = key.thread_id;
        let overview = &self.threads.overview;
        let view = self.thread_views.get(key);
        self.backend_registry.owner(id) == Some(key.backend_id)
            && self.check_thread_owner(key).is_ok()
            && !overview.is_archiving(&id)
            && !overview.archived_threads.contains(&id)
            && view.is_none_or(|v| !v.chat_widget.is_archived_view())
            && !overview.removed_threads.contains(&id)
            && !overview.is_unused_startup(id)
            && !self.threads.side_threads.contains_key(&id)
    }

    pub(super) fn update_cloud_rows(&mut self, tui: &tui::Tui, backends: &BackendSessions) {
        // Account skills also work on logins without automatic thread subscriptions.
        self.discard_revoked_cloud_skills(self.selected_backend_id());
        let owner = self.backend_registry.connected_cloud_owner();
        let slot = owner.and_then(|id| backends.listening_slot(id));
        let server = slot.map(|slot| backends.session_at(slot));
        let rows = &mut self.agents_overview.cloud_rows;
        if rows.owner != server.map(AppServerSession::backend_id) {
            rows.reset();
        }
        let Some(server) = server else { return };
        let owner = server.backend_id();
        if rows.owner.is_none() {
            rows.owner = Some(owner);
            if let AppServerRequestHandle::Cloud(handle) = server.request_handle()
                && handle.set_visible_threads(Default::default())
            {
                rows.handle = Some(handle);
            }
        }
        let Some(handle) = rows.handle.clone() else {
            return;
        };
        let current = self.thread_views.current_key();
        let editing = current
            .filter(|k| k.backend_id == owner && self.chat_widget.cloud_connection_pending());
        let mut wanted = Vec::new();
        if self.overview_selected_index().is_some() {
            let state = self.agents_overview.view();
            if state.connection_notice.is_none() {
                let manual = &self.agents_overview.cloud_rows.manual;
                let tasks = state.revealed_threads.iter().copied().filter(|k| {
                    k.backend_id == owner && !manual.contains(k) && self.eligible_cloud_row(*k)
                });
                wanted.extend(tasks.take(MAX_SUBSCRIBED_THREADS));
            }
        }
        if let Some(key) = editing.filter(|k| self.eligible_cloud_row(*k)) {
            wanted.retain(|k| *k != key);
            wanted.insert(0, key);
            wanted.truncate(MAX_SUBSCRIBED_THREADS);
        }
        let rows = &mut self.agents_overview.cloud_rows;
        if wanted != rows.wanted || (!wanted.is_empty() && !handle.model_catalog_is_current()) {
            let denied = self.check_cloud_access(owner).is_err();
            let rows = &mut self.agents_overview.cloud_rows;
            if editing.is_some_and(|k| denied || (rows.contains(k) && !wanted.contains(&k))) {
                let editor = &mut self.thread_views.current_mut().chat_widget;
                editor.fail_cloud_connection();
            }
            if denied {
                return;
            }
            handle
                .set_visible_threads(wanted.iter().map(|key| key.thread_id.to_string()).collect());
            rows.rows.retain(|key, _| wanted.contains(key));
            for key in rows.wanted.iter().filter(|key| !wanted.contains(key)) {
                if self.thread_views.get(*key).is_some_and(|v| {
                    v.chat_widget.cloud_connection_pending()
                        && !v.chat_widget.has_unsent_input()
                        && v.event_store().is_none()
                }) {
                    self.thread_views.remove(*key);
                }
            }
            rows.wanted.clone_from(&wanted);
            rows.capacity_check = None;
            tui.frame_requester().schedule_frame();
        }
        // Don't reselect the parent between the fork shortcut and its queued handoff.
        // A saved login can also change in the external editor. Revoke even buffered success.
        let selecting = editing.filter(|_| {
            !self.chat_widget.fork_in_progress
                && self.chat_widget.external_editor_state() == ExternalEditorState::Closed
        });
        let rows = &mut self.agents_overview.cloud_rows;
        let mut loading = 0;
        for (key, row) in &mut rows.rows {
            if Some(*key) != selecting {
                row.cancel_selection();
            }
            loading += usize::from(row.work.is_some());
        }
        let now = Instant::now();
        for key in wanted {
            let id = key.thread_id;
            let focused = Some(key) == editing;
            let channel = self.threads.thread_event_channels.get(&id);
            // An early notification can create a channel without a session.
            let live = channel.is_some_and(|c| {
                !c.history_may_be_incomplete && c.attachment() == ThreadEventAttachment::Live
            });
            let parked = self.threads.parked_stores.get(&key);
            let warm = parked.is_some_and(|p| self.thread_views.owns_parked_view(key, &p.store));
            let attached =
                channel.is_some_and(|c| c.store.try_lock().is_ok_and(|s| s.session.is_some()));
            let resident = live && attached;
            if warm || (!focused && attached) {
                let overview = &mut self.threads.overview;
                overview.dispatched_requests.entry(id).or_default();
                self.agents_overview.cloud_rows.rows.remove(&key);
                continue;
            }
            let rows = &mut self.agents_overview.cloud_rows;
            if rows.manual.contains(&key) {
                continue;
            }
            let row = rows.rows.entry(key).or_default();
            let listed = self.threads.overview.listed(id);
            if let Some(task) = listed.filter(|task| task.name != row.listed_name) {
                row.rename = (row.work.is_some() || row.cache.is_some()).then(|| task.name.clone());
                row.listed_name.clone_from(&task.name);
            }
            if !focused {
                row.preview = None;
            }
            if row.work.is_some() || (loading >= CONCURRENT_PRELOADS && !focused) {
                continue;
            }
            if let Some(at) = row.retry_at.filter(|at| *at > now) {
                tui.frame_requester().schedule_frame_in(at - now);
                continue;
            }
            if resident || row.cache.is_some() {
                if Some(key) == selecting {
                    let handle = handle.clone();
                    let (admission, reply) = selection::start(handle, id);
                    row.selection = Some(admission);
                    row.work = Some(rows.opens.spawn(async move {
                        let current = reply.await?;
                        color_eyre::eyre::ensure!(current, "Cloud attachment changed");
                        Ok(Progress::Selected)
                    }));
                }
                continue;
            }
            row.selection = None;
            let full = rows.reserved.len() >= MAX_SUBSCRIBED_THREADS;
            if full && !focused && !rows.reserved.contains(&key) {
                if rows.capacity_check.is_none() {
                    rows.capacity_check = Some(key);
                    let mut worker = server.request_view();
                    row.work = Some(rows.opens.spawn(async move {
                        let loaded = worker.thread_loaded_list(Default::default()).await?;
                        Ok(Progress::Loaded(loaded.data))
                    }));
                    loading += 1;
                }
                continue;
            }
            rows.reserved.insert(key);
            let bootstrap = Arc::clone(&rows.bootstrap);
            let Some(settings) = self.cloud_settings(backends, owner) else {
                continue;
            };
            let mut host = server.request_view();
            let setup = (!backends.settings.is_empty()).then(|| server.request_view());
            let load = self.agents_overview.cloud_rows.opens.spawn(async move {
                let local = settings.local_settings;
                let model = crate::app_server_session::ResumeModelSettings::RestoreFromThread;
                let scope = crate::app_server_session::HistoryHydrationScope::VisibleCloud;
                let config = settings.config.clone();
                let prepare = host.prepare_thread_for_navigation(
                    &local, config, id, model, scope, /*fork_parent*/ None,
                );
                let prepared = if let Some(mut setup) = setup {
                    let account = bootstrap.get_or_try_init(|| setup.bootstrap(&settings.config));
                    tokio::try_join!(prepare, account)?.0
                } else {
                    prepare.await?
                };
                let PreparedNavigation::Cloud(prepared) = prepared else {
                    unreachable!()
                };
                let started = prepared.started;
                let capacity = THREAD_EVENT_CHANNEL_CAPACITY;
                let mut store =
                    ThreadEventStore::new_with_session(capacity, started.session, started.turns);
                store.preloaded = true;
                let cache = Cached {
                    store,
                    metadata: prepared.metadata,
                    blocks_direct_input: started.blocks_direct_input,
                };
                Ok(Progress::Prepared(Box::new(cache), prepared.scoped))
            });
            let row = self.agents_overview.cloud_rows.rows.entry(key).or_default();
            row.work = Some(load);
            loading += 1;
            if focused {
                let chat = &mut self.thread_views.current_mut().chat_widget;
                chat.begin_cloud_connection(id, chat.thread_name());
            }
        }
    }

    pub(super) async fn finish_cloud_row(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        key: ThreadKey,
        result: Result<Progress>,
    ) {
        let (owner, id) = (key.backend_id, key.thread_id);
        let editing = self.thread_views.current_key() == Some(key)
            && self.chat_widget.cloud_connection_pending();
        if editing && matches!(result, Ok(Progress::Selected)) {
            use futures::FutureExt;
            let server = backends.session_at_mut(backends.registered_slot(owner));
            // Service pending invalidations before installing history. Yield a busy inbox
            // to the UI and recheck the saved login on the next local selection.
            const BATCH: usize = 8;
            for count in 1..=BATCH {
                let next = tokio::task::unconstrained(server.next_event());
                let Some(Some(event)) = next.now_or_never() else {
                    break;
                };
                self.handle_backend_event(server, event).await;
                if count == BATCH {
                    return;
                }
            }
        }
        let rows = &mut self.agents_overview.cloud_rows;
        if !rows.preparing(key) {
            return;
        }
        if let Err(err) = &result
            && let Some(TypedRequestError::Transport { source, .. }) = err.downcast_ref()
        {
            if matches!(source.get_ref(), Some(e) if e.is::<CloudRecoverySignInChanged>()) {
                // All rows share these pinned credentials.
                rows.require_sign_in(owner);
            } else if source.kind() == std::io::ErrorKind::Unsupported {
                rows.manual.insert(key);
                rows.rows.remove(&key);
            }
        }
        if let Err(reason) = self.check_cloud_access(owner) {
            if self.agents_overview.cloud_rows.sign_in_required(owner) {
                self.cancel_agents_overview_refresh(owner);
            }
            if self.chat_widget.cloud_connection_pending() && self.selected_backend_id() == owner {
                self.chat_widget.cancel_startup_submission();
                self.chat_widget
                    .set_footer_hint_override(Some(vec![(reason.into(), String::new())]));
            }
            return;
        }
        let rows = &mut self.agents_overview.cloud_rows;
        if editing && rows.manual.contains(&key) {
            return self.prompt_cloud_retry(key);
        }
        let Some(row) = rows.rows.get_mut(&key) else {
            return;
        };
        let selecting = row.selection.take().is_some();
        match result {
            Ok(Progress::Loaded(_)) if rows.capacity_check != Some(key) => {}
            Ok(Progress::Loaded(ids)) => {
                rows.reserved
                    .retain(|k| rows.wanted.contains(k) || ids.contains(&k.thread_id.to_string()));
            }
            Ok(Progress::Prepared(cache, scoped)) => {
                // Live replies can arrive before the commit acknowledgment.
                let overview = &mut self.threads.overview;
                overview.dispatched_requests.entry(id).or_default();
                row.cache = Some(cache);
                row.work = Some(Task::spawn(async move {
                    scoped.commit_prepared_resume().await?;
                    Ok(Progress::Committed)
                }));
            }
            Ok(Progress::Selected) if editing && selecting => {
                let Row { cache, rename, .. } = rows.rows.remove(&key).unwrap_or_default();
                let fresh = cache.is_some();
                let server = backends.session_at_mut(backends.registered_slot(owner));
                if let Some(mut cache) = cache {
                    if let (Some(session), Some(rename)) = (&mut cache.store.session, rename) {
                        session.thread_name = rename;
                    }
                    self.install_cloud_row(tui, server, key, *cache).await;
                }
                // While connecting, replay cannot submit ListSkills. Warm a cold account once.
                self.preload_cloud_account_skills(server);
                let handoff = self.chat_widget.pause_input_for_resume_handoff();
                self.chat_widget.finish_cloud_connection(id);
                self.drain_outgoing_thread_events(/*reattached*/ None).await;
                self.replay_agents_overview_requests(server, id).await;
                self.chat_widget.warn_unconfirmed_input(fresh);
                drop(handoff);
                self.chat_widget.maybe_send_next_queued_input();
                tui.frame_requester().schedule_frame();
            }
            Ok(Progress::Selected | Progress::Committed) => row.retry = Duration::ZERO,
            Err(err) if crate::session_start::is_archived_session_error(&err, id) => {
                self.cancel_archived_cloud_send(key);
                self.archive_agents_overview_thread(id);
                self.repaint_agents_overview();
            }
            Err(err) => {
                rows.capacity_check = None;
                if selecting && let Some(channel) = self.threads.thread_event_channels.get_mut(&id)
                {
                    channel.mark_history_gap();
                }
                tracing::warn!(%err, id = %id, "failed to prepare visible Cloud thread");
                row.retry();
                tui.frame_requester().schedule_frame_in(row.retry);
                if editing && !selecting {
                    rows.manual.insert(key);
                    rows.rows.remove(&key);
                    self.prompt_cloud_retry(key);
                }
            }
        }
    }
}
