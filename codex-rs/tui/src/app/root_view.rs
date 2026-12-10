//! Command Center root handoffs for conversations whose original subscription survived navigation.
//! Only the original parked event store can vouch for a root widget's continuity.

use super::agent_navigation::AgentNavigationState;
use super::agent_navigation::AgentPickerThreadVisibility;
use super::app_server_requests::BufferedServerRequest;
use super::resume_preparation::BackendSettings;
use super::resume_preparation::RuntimeOverrides;
use super::thread_events::ThreadEventStore;
use super::*;
use crate::app_server_session::source_agent_path;
use crate::backend_id::ThreadKey;
use crate::status::StatusAccountDisplay;
use codex_app_server_protocol::ThreadStatus;
use codex_config::types::ResumeCwdMode;

pub(super) struct RootContext {
    settings: BackendSettings,
    pub(super) parked_at: std::time::Instant,
    feedback_audience: FeedbackAudience,
    pub(super) navigation: AgentNavigationState,
}

pub(super) struct LoadedRoot {
    store: Arc<Mutex<ThreadEventStore>>,
    session: ThreadSessionState,
    runtime: RuntimeOverrides,
}

impl BackendSettings {
    // The picker keeps explicit choices. Command Center derives the task's overrides for /cd.
    fn root_runtime(&self, task: &Config, base: &Config, picker: bool) -> Option<RuntimeOverrides> {
        let policy = task.permissions.approval_policy.value();
        let profile = RuntimePermissionProfileOverride::from_restored_config(task);
        let same_policy = policy == base.permissions.approval_policy.value();
        let same_profile = profile.matches_config(base);
        let same_reviewer = task.approvals_reviewer == base.approvals_reviewer;
        let mut runtime = self.runtime.clone();
        let requested = if picker {
            let explicit = runtime.explicit_permissions();
            runtime.approval_policy = runtime.approval_policy.filter(|_| explicit.approval_policy);
            runtime.permission_profile = runtime.permission_profile.filter(|_| explicit.profile);
            &runtime
        } else {
            let restored = RuntimeApprovalPolicyOverride::Restored(policy.into());
            runtime.approval_policy = (!same_policy).then_some(restored);
            runtime.approvals_reviewer = None;
            runtime.permission_profile = (!same_profile || !same_reviewer).then_some(profile);
            &self.runtime
        };
        let remote = self.target.uses_remote_workspace();
        let selected = requested.approval_policy.map(|p| p.policy().to_core());
        let reviewer = requested.approvals_reviewer;
        let profile = requested.permission_profile.as_ref();
        (selected.map_or(remote || same_policy, |p| p == policy)
            && reviewer.map_or(remote || same_reviewer, |r| r == task.approvals_reviewer)
            && profile.map_or(remote || same_profile, |p| p.matches_config(task)))
        .then_some(runtime)
    }
}

impl RootContext {
    pub(super) fn target(&self) -> &AppServerTarget {
        &self.settings.target
    }
}

impl App {
    pub(super) fn forget_parked_root(&mut self, key: ThreadKey) {
        self.threads.parked_stores.remove(&key);
        self.invalidate_parked_view(key);
    }

    pub(super) fn invalidate_parked_view(&mut self, key: ThreadKey) {
        if let Some(view) = self.thread_views.get_mut(key)
            && let Some(root) = view.parked.take()
        {
            if let Some(parked) = self.threads.parked_stores.get_mut(&key)
                && view.receives_from(&parked.store)
            {
                parked.invalidated = Some(Box::new(root.navigation));
            }
            self.thread_views.retire_passive_subscription(key);
            self.invalidate_thread_view(key);
        }
    }

    pub(super) fn invalidate_parked_views(&mut self, owner: crate::backend_id::BackendId) {
        let selected = self.thread_views.current_key();
        let keys: Vec<_> = self
            .thread_views
            .iter_mut()
            .filter(|(key, view)| *key != selected && view.parked.is_some())
            .filter_map(|(key, _)| key.filter(|key| key.backend_id == owner))
            .collect();
        for key in keys {
            self.invalidate_parked_view(key);
        }
    }

    pub(super) async fn capture_root_for_navigation(&mut self) {
        // An untouched thread can reopen from its saved session even if its editor is replaced.
        if let Some(key) = self.thread_views.current_key()
            && let Some(blank) = self.threads.overview.blank_sessions.get_mut(&key.thread_id)
            && let Some(channel) = self.threads.thread_event_channels.get(&key.thread_id)
            && channel
                .backend_id
                .is_none_or(|owner| owner == key.backend_id)
            && let Some(session) = channel.store.lock().await.session.as_ref()
        {
            blank.session = session.clone();
        }

        let Some(id) = self.primary_thread_id else {
            return;
        };
        let key = self.thread_view_key(id);
        if self.selected_backend_id() != key.backend_id {
            return;
        }
        for (child, entry) in self.threads.agent_navigation.ordered_threads() {
            if entry.is_running
                && !self.threads.thread_event_channels.contains_key(&child)
                && self.backend_registry.observe(key.backend_id, child)
            {
                let requests = &mut self.threads.overview.dispatched_requests;
                requests.entry(id).or_default();
                requests.entry(child).or_default();
            }
        }
        // The full-screen picker is mounted on its outgoing widget. Finish its
        // selection before checking for task-specific modals such as approvals.
        if self.thread_views.current_key() == Some(key)
            && !self.agents_overview.workspace.is_open()
            && self.agents_overview_present()
        {
            if let Ok(mut picker) = self.agents_overview.view_state.lock() {
                picker.completion = Some(crate::bottom_pane::ViewCompletion::Accepted);
            }
            self.chat_widget.pre_draw_tick();
        }
        let view = self.thread_views.get(key);
        let retainable = self.pending_thread_switch_resets == 0
            && !self.reconnect.offline
            && self.voice_owner_thread_id().is_none()
            && !self.chat_widget.fork_in_progress
            && view
                .is_some_and(|view| view.chat_widget.has_retainable_thread(id) && view.can_park());
        let root = retainable.then(|| RootContext {
            settings: self.backend_settings(),
            parked_at: std::time::Instant::now(),
            feedback_audience: self.feedback_audience,
            navigation: AgentNavigationState::default(),
        });
        if let Some(view) = self.thread_views.get_mut(key) {
            view.parked = root;
        }
    }

    pub(super) async fn prepare_loaded_root(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        key: ThreadKey,
        backend: &BackendSettings,
        picker: bool,
    ) -> std::result::Result<Option<LoadedRoot>, AppRunControl> {
        let store = self
            .threads
            .parked_stores
            .get(&key)
            .map(|parked| Arc::clone(&parked.store));
        let Some((view, store)) = self.thread_views.get(key).zip(store) else {
            return Ok(None);
        };
        let Some(root) = &view.parked else {
            return Ok(None);
        };
        let overview = &self.threads.overview;
        let same_backend = self.selected_backend_id() == key.backend_id;
        if self.thread_views.current_key() == Some(key)
            || (same_backend && self.reconnect.offline)
            || self.voice_owner_thread_id().is_some()
            || self.windows_sandbox_blocks_thread_switch()
            || self.pending_thread_switch_resets != 0
            || overview.pending_archives.contains_key(&key.thread_id)
        {
            return Ok(None);
        }
        let widget = &view.chat_widget;
        let catalog = widget.model_catalog();
        if same_backend
            && !Arc::ptr_eq(&catalog, &self.model_catalog)
            && (catalog.provider() != self.model_catalog.provider()
                || (widget.status_account_display() == Some(&StatusAccountDisplay::ApiKey)
                    && widget.session_cwd() != self.chat_widget.session_cwd()))
        {
            return Ok(None);
        }
        let cwd = widget.session_cwd().to_path_buf();
        let target = &backend.target;
        let remote = target.uses_remote_workspace();
        let Some(resume_cwd) = self.resume_cwd_context(
            target,
            &backend.local_settings,
            backend.config.cwd.as_path(),
            backend.runtime.working_directory.as_deref(),
            server.remote_cwd_override(),
        ) else {
            return Ok(None);
        };
        let required_cwd = match resume_cwd.mode {
            Some(ResumeCwdMode::Current) => Some(resume_cwd.remembered_current_cwd),
            Some(ResumeCwdMode::Session) => None,
            None => picker.then_some(resume_cwd.current_cwd),
        };
        if !remote
            && required_cwd
                .is_some_and(|required| crate::session_resume::cwds_differ(required, &cwd))
        {
            return Ok(None);
        }
        if !view.receives_from(&store)
            || !widget.has_retainable_thread(key.thread_id)
            || !view.matches_backend_config(&backend.config)
            || (same_backend && !view.matches_account(&self.chat_widget))
            || backend.target != root.settings.target
            || backend.runtime.working_directory != root.settings.runtime.working_directory
        {
            return Ok(None);
        }
        let Some(session) = store.lock().await.session.clone() else {
            return Ok(None);
        };
        if !session.thread_settings_confirmed
            || super::resume_preparation::needs_remote_provider_config(
                server.thread_params_mode(),
                &session.model_provider_id,
            )
        {
            return Ok(None);
        }
        // Trust and local policy can change while a live root keeps receiving deltas.
        let id = key.thread_id;
        let row = overview.threads.get(&id).and_then(Option::as_ref);
        let resumed = row.or_else(|| overview.search_matches.get(&id)).cloned();
        if matches!(target, AppServerTarget::LocalDaemon { .. }) && resumed.is_none() {
            return Ok(None);
        }
        let config_cwd = if remote {
            backend.config.cwd.to_path_buf()
        } else {
            cwd.clone()
        };
        let fallback = (&backend.config, &backend.local_settings);
        let Ok((mut config, local_settings)) = self
            .rebuild_config_for_resume_or_fallback(config_cwd, fallback, target)
            .await
        else {
            return Ok(None);
        };
        let layers = root.settings.config.config_layer_stack.clone();
        let active = widget.config_ref();
        let Some(runtime) = backend.root_runtime(active, &config, picker) else {
            return Ok(None);
        };
        if config.config_layer_stack != layers
            || active.config_layer_stack != layers
            || widget.needs_config_rebuild
            || local_settings != root.settings.local_settings
            || local_settings != widget.local_settings
        {
            return Ok(None);
        }
        if picker
            && self.reject_remote_resume_permission_override(&config, target, &backend.runtime)
        {
            return Err(AppRunControl::Continue);
        }
        let updated = self
            .confirm_directory_trust_for_target(
                tui,
                server,
                target,
                &local_settings,
                &mut config,
                &cwd,
                crate::onboarding::DirectoryTrustOptions {
                    resumed_thread: resumed.as_ref(),
                    ..Default::default()
                },
                /*startup_draft*/ None,
            )
            .await?;
        if updated.is_some() || config.config_layer_stack != layers {
            return Ok(None);
        }
        Ok(Some(LoadedRoot {
            store,
            session,
            runtime,
        }))
    }

    pub(super) async fn begin_loaded_handoff(
        &mut self,
        tui: &mut tui::Tui,
        server: &AppServerSession,
        id: ThreadId,
    ) -> Option<Arc<()>> {
        let guard = self.chat_widget.pause_input_for_resume_handoff();
        self.drain_outgoing_thread_events(/*reattached*/ None).await;
        if server.thread_params_mode() == crate::app_server_session::ThreadParamsMode::Cloud {
            self.cancel_cloud_inventory_refresh(server).await;
            let writable = match server.request_handle() {
                AppServerRequestHandle::Cloud(cloud) => cloud
                    .select_loaded_thread(id.to_string())
                    .await
                    .unwrap_or(false),
                _ => false,
            };
            if !writable {
                self.invalidate_parked_view(server.backend_id().thread(id));
                drop(guard);
                self.chat_widget.maybe_send_next_queued_input();
                tui.frame_requester().schedule_frame();
                return None;
            }
        }
        if !self.docked_task_opening(tui) {
            tui.defer_thread_switch_clear();
        }
        Some(guard)
    }

    pub(super) async fn select_loaded_root(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        key: ThreadKey,
        from_picker: bool,
    ) -> Result<Option<AppRunControl>> {
        // The same-backend picker interrupts recovery before issuing its cold resume.
        if (from_picker && self.reconnect.cloud_resume.is_some())
            || !self.threads.parked_stores.contains_key(&key)
        {
            return Ok(None);
        }
        let prepared = match self
            .prepare_loaded_root(tui, server, key, &self.backend_settings(), from_picker)
            .await
        {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Ok(None),
            Err(control) => return Ok(Some(control)),
        };
        if !from_picker {
            self.paint_docked_task_opening(tui, key.thread_id)?;
        }
        let Some(_guard) = self.begin_loaded_handoff(tui, server, key.thread_id).await else {
            return Ok(None);
        };
        self.capture_root_for_navigation().await;
        self.capture_session_inputs().await;
        self.detach_idle_threads_for_navigation(server, key).await;
        self.save_active_thread_state().await;
        self.activate_loaded_root(tui, server, key, prepared).await;
        Ok(Some(AppRunControl::Continue))
    }

    pub(super) async fn activate_loaded_root(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        key: ThreadKey,
        prepared: LoadedRoot,
    ) {
        let id = key.thread_id;
        let previous = self.thread_views.current_key();
        let same_backend = self.thread_views.selected_backend_id() == key.backend_id;
        let enabled_at_startup = self.chat_widget.statusline_feature_enabled;
        let retain_previous = self.reset_thread_event_state_for(Some(key)).await;
        self.threads.parked_stores.remove(&key);
        let channel = self.ensure_thread_channel(id);
        channel.backend_id = Some(key.backend_id);
        channel.store = prepared.store;
        let Some(view) = self.thread_views.get_mut(key) else {
            unreachable!("the prepared root owns its retained widget");
        };
        let Some(root) = view.parked.take() else {
            unreachable!("the rooted view was validated before handoff");
        };
        if same_backend {
            view.chat_widget
                .refresh_retained_model_catalog(Arc::clone(&self.model_catalog));
        } else {
            view.chat_widget.statusline_blocked_by_policy =
                server.loaded_statusline_blocked(enabled_at_startup).await;
            self.model_catalog = view.chat_widget.model_catalog();
        }
        self.feedback_audience = root.feedback_audience;
        self.threads.agent_navigation = root.navigation;
        self.primary_thread_id = Some(id);
        self.threads.overview.hidden_threads.remove(&id);
        self.local_settings = root.settings.local_settings;
        self.config = if root.settings.target.uses_remote_workspace() {
            root.settings.config
        } else {
            view.chat_widget.config_ref().clone()
        };
        Self::sync_session_permissions(&mut self.config, &prepared.session);
        self.primary_session_configured = Some(prepared.session);
        self.adopt_runtime_overrides(prepared.runtime);
        let preserve = self.prepare_screen_for_selection(tui, id);
        let frame = preserve.then(|| std::mem::take(&mut self.conversation_frame));
        self.select_loaded_view(key);
        if !retain_previous && let Some(previous) = previous {
            self.thread_views.remove(previous);
        }
        if let Some(frame) = frame {
            self.conversation_frame = frame;
        }
        self.reconcile_local_permissions();
        self.refresh_server_version_overview_notice(CODEX_CLI_VERSION);
        let notify = &self.local_settings.tui.notification_settings;
        tui.set_notification_settings(notify.method, notify.condition);
        self.file_search
            .update_search_dir(self.config.cwd.to_path_buf());
        self.remember_attached_host_project(server);
        let navigation = &mut self.threads.agent_navigation;
        if navigation.picker_refresh.take().is_some() || navigation.needs_discovery {
            self.refresh_agent_picker_threads(server, id);
        }
        self.finish_resident_selection(tui, server, id).await;
        if self.agents_overview.workspace.is_open() {
            self.focus_workspace_composer(tui);
            self.repaint_agents_overview();
        }
        self.replay_agents_overview_requests(server, id).await;
        self.maybe_prompt_resume_paused_goal_after_resume(server, id)
            .await;
        let mode = super::thread_attachment::SelectionMode::Live;
        self.finish_thread_selection(tui, /*previous_thread_id*/ None, id, mode)
            .await;
        self.drain_outgoing_thread_events(/*reattached*/ None).await;
        self.statusline_metrics.begin_visit();
    }

    pub(super) async fn observe_parked_child_lifecycle(
        &mut self,
        key: ThreadKey,
        notification: &ServerNotification,
    ) {
        let id = key.thread_id;
        // An older completion must not stop a newer turn.
        if matches!(notification, ServerNotification::TurnCompleted(_))
            && let Some(parked) = self.threads.parked_stores.get(&key)
            && parked.store.lock().await.active_turn_id().is_some()
        {
            return;
        }
        let mut update = |apply: &dyn Fn(&mut AgentNavigationState)| {
            for (root, navigation, _) in self
                .thread_views
                .parked_trees(key, &mut self.threads.parked_stores)
            {
                if let Some(pane) = self.threads.sidebars.get_mut(&Some(root)) {
                    pane.agents.observe_status(notification);
                }
                if root != id {
                    apply(navigation);
                }
            }
        };
        if let Some(visibility) = AgentPickerThreadVisibility::for_notification(notification) {
            update(&|nav| nav.set_picker_thread_visibility(id, visibility));
            return;
        }
        match notification {
            ServerNotification::TurnStarted(_) => update(&|nav| nav.mark_running(id)),
            ServerNotification::TurnCompleted(event)
                if event.turn.status != TurnStatus::InProgress =>
            {
                update(&|nav| nav.mark_stopped(id));
            }
            ServerNotification::ThreadDeleted(_) => update(&|nav| nav.remove(id)),
            ServerNotification::ThreadClosed(_) => update(&|nav| nav.mark_closed(id)),
            ServerNotification::ThreadStatusChanged(event) => {
                let running = matches!(event.status, ThreadStatus::Active { .. });
                update(&|nav| nav.set_running(id, running));
            }
            ServerNotification::ThreadStarted(_)
            | ServerNotification::ItemStarted(_)
            | ServerNotification::ItemCompleted(_) => update(&|_| {}),
            _ => {}
        }
    }

    pub(super) fn observe_parked_subagent(
        &mut self,
        key: ThreadKey,
        thread: &codex_app_server_protocol::Thread,
    ) -> Option<&mut Vec<BufferedServerRequest>> {
        let id = key.thread_id;
        let parent = super::loaded_threads::thread_spawn_parent_thread_id(&thread.source)?;
        let parent = key.backend_id.thread(parent);
        self.update_parked_child(parent, id, /*confirmed*/ true, |navigation, widget| {
            let nickname = thread.agent_nickname.clone();
            let role = thread.agent_role.clone();
            let closed = matches!(thread.status, ThreadStatus::NotLoaded);
            navigation.upsert(id, nickname.clone(), role.clone(), closed);
            navigation.set_agent_path(id, source_agent_path(&thread.source));
            navigation.set_running(id, matches!(thread.status, ThreadStatus::Active { .. }));
            if crate::app_server_session::thread_blocks_direct_input(thread) {
                navigation.mark_parent_owned(id);
            }
            if let Some(widget) = widget {
                widget.set_collab_agent_metadata(id, nickname, role);
            }
        })
    }

    /// An agent can be resumed as a root while its ancestor is parked.
    pub(super) fn shares_parked_child(&mut self, parent: ThreadKey, child: ThreadId) -> bool {
        let navigation = &self.threads.agent_navigation;
        let owns = |id| self.primary_thread_id == Some(id) || navigation.get(&id).is_some();
        parent.backend_id == self.selected_backend_id()
            && (owns(parent.thread_id) || owns(child))
            && self
                .thread_views
                .parked_trees(parent, &mut self.threads.parked_stores)
                .next()
                .is_some()
    }

    pub(super) fn update_parked_child(
        &mut self,
        parent: ThreadKey,
        child: ThreadId,
        confirmed: bool,
        mut update: impl FnMut(&mut AgentNavigationState, Option<&mut ChatWidget>),
    ) -> Option<&mut Vec<BufferedServerRequest>> {
        let mut trees = self
            .thread_views
            .parked_trees(parent, &mut self.threads.parked_stores)
            .peekable();
        if trees.peek().is_none() || !self.backend_registry.observe(parent.backend_id, child) {
            return None;
        }
        for (root, navigation, widget) in trees {
            if widget
                .as_ref()
                .is_some_and(|w| w.local_settings.workspace_enabled(w.config_ref()))
            {
                let agents = &mut self.threads.sidebars.entry(Some(root)).or_default().agents;
                navigation.needs_discovery |=
                    agents.observe_parked_child(root, parent.thread_id, child, confirmed);
            }
            update(navigation, widget);
        }
        if self.shares_parked_child(parent, child) {
            return None;
        }
        let requests = &mut self.threads.overview.dispatched_requests;
        Some(requests.entry(child).or_default())
    }
}

impl super::thread_views::ThreadViews {
    fn parked_trees<'a>(
        &'a mut self,
        key: ThreadKey,
        stores: &'a mut HashMap<ThreadKey, super::backend_threads::ParkedSubscription>,
    ) -> impl Iterator<
        Item = (
            ThreadId,
            &'a mut AgentNavigationState,
            Option<&'a mut ChatWidget>,
        ),
    > {
        let invalidated = stores.iter_mut().filter_map(move |(&owner, parked)| {
            let nav = parked.invalidated.as_deref_mut()?;
            (owner.backend_id == key.backend_id
                && (owner == key || nav.get(&key.thread_id).is_some()))
            .then_some((owner.thread_id, nav, None))
        });
        self.iter_mut()
            .filter_map(move |(owner, view)| {
                let owner = owner.filter(|id| id.backend_id == key.backend_id)?;
                let navigation = &mut view.parked.as_mut()?.navigation;
                let belongs_to_tree = owner == key || navigation.get(&key.thread_id).is_some();
                belongs_to_tree.then_some((
                    owner.thread_id,
                    navigation,
                    Some(&mut view.chat_widget),
                ))
            })
            .chain(invalidated)
    }
}
