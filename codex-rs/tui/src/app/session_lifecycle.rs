//! Session, resume, fork, and subagent selection lifecycle for the TUI app.
//!
//! This module owns the high-level transitions between app-server threads: starting fresh sessions,
//! resuming/forking saved sessions, replacing ChatWidget instances, and maintaining the agent picker
//! cache used for multi-agent navigation.

use super::agent_picker::AGENT_PICKER_VIEW_ID;
use super::app_server_event_targets::ServerNotificationThreadTarget;
use super::app_server_event_targets::server_notification_thread_target;
use super::app_server_event_targets::server_request_thread_id;
use super::thread_attachment::ChannelMode;
use super::thread_attachment::PreparedAttachment;
use super::thread_attachment::Selection;
use super::thread_attachment::SelectionMode;
use super::*;
use crate::app_server_session::CloudThreadStart;
use crate::app_server_session::SessionAccount;
use crate::app_server_session::SideChatStorage;
use crate::app_server_session::is_server_shutting_down_error;
use crate::app_server_session::source_agent_path;
use crate::app_server_session::thread_blocks_direct_input;
use crate::bottom_pane::MentionBinding;
use crate::chatwidget::ThreadInputStateRestoreMode;
use crate::chatwidget::UserMessage;
use crate::multi_agents::SubAgentActivityDisplay;
use crate::startup_draft::StartupDraftPump;
use codex_app_server_protocol::SkillScope;
use codex_app_server_protocol::ThreadNameUpdatedNotification;
use codex_app_server_protocol::ThreadPrepareApprovedPlanParams;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeOrigin {
    Manual,
    BackendSwitch,
}

#[derive(Clone, Copy)]
pub(super) enum ThreadAttachPresentation {
    /// A primary thread created by thread/start, without inherited history.
    Fresh,
    /// A fresh thread whose terminal clear succeeded before its backend was adopted.
    FreshAfterClear,
    /// A fresh thread whose startup composer is already visible.
    FreshWithDraft,
    SessionLineage,
    /// Outgoing events were drained and the terminal handoff prepared before capture.
    SessionLineageAfterClear,
}

pub(super) enum FreshSessionStart {
    NewConversation,
    PreserveCurrentView(Option<ThreadStartSource>),
}

pub(super) struct PreparedFreshSession {
    pub(super) started: AppServerStartedThread,
    pub(super) provider_fallback: Option<crate::app_server_session::ProviderModelFallback>,
    pub(super) provider_warning: Option<crate::model_catalog::ModelListWarning>,
    pub(super) thread: Box<codex_app_server_protocol::Thread>,
    pub(super) config: Config,
    pub(super) local_settings: crate::local_settings::LocalSettings,
    pub(super) saved_cloud_environment: Option<(
        crate::backend_id::BackendId,
        codex_app_server_client::SavedEnvironment,
    )>,
}

/// Reports whether a loaded-thread backfill completed and which descendants already had their
/// liveness metadata refreshed, allowing the picker to skip duplicate `thread/read` requests.
#[derive(Default)]
pub(super) struct LoadedSubagentBackfill {
    pub(super) completed: bool,
    pub(super) refreshed_thread_ids: HashSet<ThreadId>,
}

impl App {
    pub(super) async fn open_agent_picker(&mut self, app_server: &mut AppServerSession) {
        let backfill = if self.task_root.is_none() {
            self.backfill_loaded_subagent_threads(app_server).await
        } else {
            LoadedSubagentBackfill::default()
        };
        // V2 subagents are identified by canonical paths observed from activity events or loaded
        // thread metadata. A buffered active turn is positive liveness evidence; a completed
        // snapshot is terminal evidence. An empty store does not clear a successful spawn hint.
        let path_backed_thread_ids: Vec<_> = self
            .agents()
            .ordered_path_backed_subagent_threads(self.root_thread_id())
            .into_iter()
            .map(|(thread_id, _)| thread_id)
            .collect();
        for thread_id in path_backed_thread_ids.iter().copied() {
            if let Some(channel) = self.threads.thread_event_channels.get(&thread_id)
                && channel.attachment() == ThreadEventAttachment::Live
            {
                let Ok(store) = channel.store.try_lock() else {
                    continue;
                };
                let has_active_turn = store.active_turn_id().is_some();
                let has_terminal_snapshot = store
                    .turns
                    .last()
                    .is_some_and(|turn| !matches!(turn.status, TurnStatus::InProgress));
                drop(store);
                if has_active_turn {
                    self.agents_mut().mark_running(thread_id);
                } else if has_terminal_snapshot {
                    self.agents_mut().mark_stopped(thread_id);
                }
            } else if self.task_root.is_none()
                && !backfill.refreshed_thread_ids.contains(&thread_id)
            {
                self.refresh_agent_picker_thread_liveness(app_server, thread_id)
                    .await;
            }
        }
        let path_backed_threads = self
            .agents()
            .ordered_path_backed_subagent_threads(self.root_thread_id());
        if !path_backed_threads.is_empty() {
            let running_threads: Vec<_> = path_backed_threads
                .into_iter()
                .filter_map(|(thread_id, entry)| {
                    if !entry.is_running || entry.is_closed {
                        return None;
                    }
                    Some((thread_id, entry.agent_path.as_deref()?.trim().to_string()))
                })
                .collect();
            let mut entries = Vec::new();
            for (thread_id, agent_path) in running_threads {
                let preview =
                    if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
                        match channel.store.try_lock() {
                            Ok(store) => {
                                super::agent_status_feed::AgentStatusThreadPreview::from_store(
                                    agent_path, &store,
                                )
                            }
                            Err(_) => super::agent_status_feed::AgentStatusThreadPreview::empty(
                                agent_path,
                            ),
                        }
                    } else {
                        super::agent_status_feed::AgentStatusThreadPreview::empty(agent_path)
                    };
                entries.push(preview);
            }

            self.chat_widget
                .add_to_history(super::agent_status_feed::AgentStatusHistoryCell::new(
                    entries,
                ));
        }

        let mut thread_ids = self.agents().tracked_thread_ids();
        for thread_id in self.threads.thread_event_channels.keys().copied() {
            if !thread_ids.contains(&thread_id) {
                thread_ids.push(thread_id);
            }
        }
        for thread_id in thread_ids {
            if path_backed_thread_ids.contains(&thread_id)
                || self.threads.side_threads.contains_key(&thread_id)
                || backfill.refreshed_thread_ids.contains(&thread_id)
            {
                continue;
            }
            if self.task_root.is_none() {
                self.refresh_agent_picker_thread_liveness(app_server, thread_id)
                    .await;
            } else if self.agents().get(&thread_id).is_none() {
                self.upsert_agent_picker_thread(
                    thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
                    /*is_closed*/ false,
                );
            }
        }

        self.sync_active_agent_label();
        let has_non_primary_agent_thread = self.agents().has_child_thread(self.root_thread_id());
        if !self.config.features.enabled(Feature::Collab) && !has_non_primary_agent_thread {
            if let Some(root_thread_id) = self.root_thread_id() {
                self.refresh_agent_picker_threads(app_server, root_thread_id);
            }
            self.chat_widget.open_feature_enable_prompt(Feature::Collab);
            return;
        }

        if self.agents().is_empty() {
            self.chat_widget
                .add_info_message("No agents available yet.".to_string(), /*hint*/ None);
            return;
        }

        if !self.refresh_agent_picker() {
            let params = self.agent_picker_selection_view_params(/*selected*/ None);
            self.chat_widget.show_selection_view(params);
        }
        if let Some(root_thread_id) = self.root_thread_id() {
            self.refresh_agent_picker_threads(app_server, root_thread_id);
        }
    }

    pub(super) fn agent_picker_selection_view_params(
        &mut self,
        selected: Option<ThreadId>,
    ) -> SelectionViewParams {
        let mut threads = self.agents().visible_threads();
        let pending = &self.agents().pending_approvals;
        threads.sort_by_key(|(id, _)| !pending.contains(id));
        let mut row_ids = Vec::with_capacity(threads.len());
        let mut initial_selected_idx = None;
        let items: Vec<SelectionItem> = threads
            .into_iter()
            .enumerate()
            .map(|(idx, (thread_id, entry))| {
                row_ids.push(thread_id);
                let is_pending = pending.contains(&thread_id);
                let is_current = self.active_thread_id() == Some(thread_id);
                if selected == Some(thread_id)
                    || initial_selected_idx.is_none() && (is_pending || is_current)
                {
                    initial_selected_idx = Some(idx);
                }
                let name = self.thread_label(thread_id);
                let uuid = thread_id.to_string();
                SelectionItem {
                    name: if is_pending {
                        format!("{name} (needs approval)")
                    } else {
                        name.clone()
                    },
                    name_prefix_spans: agent_picker_status_dot_spans(entry.is_closed),
                    description: Some(uuid.clone()),
                    is_current,
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::SelectAgentThread(thread_id));
                    })],
                    dismiss_on_select: true,
                    search_value: Some(format!("{name} {uuid}")),
                    ..Default::default()
                }
            })
            .collect();
        self.agents_mut().picker_row_ids = row_ids;

        SelectionViewParams {
            view_id: Some(AGENT_PICKER_VIEW_ID),
            title: Some("Subagents".to_string()),
            subtitle: Some(AgentNavigationState::picker_subtitle()),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            initial_selected_idx,
            ..SelectionViewParams::picker()
        }
    }

    pub(super) fn is_terminal_thread_read_error(err: &color_eyre::Report) -> bool {
        err.chain()
            .any(|cause| cause.to_string().contains("thread not loaded:"))
    }

    pub(super) fn closed_state_for_thread_read_error(
        err: &color_eyre::Report,
        existing_is_closed: Option<bool>,
    ) -> bool {
        Self::is_terminal_thread_read_error(err) || existing_is_closed.unwrap_or(false)
    }

    pub(super) fn can_fallback_from_include_turns_error(err: &color_eyre::Report) -> bool {
        err.chain().any(|cause| {
            let message = cause.to_string();
            message.contains("includeTurns is unavailable before first user message")
                || message.contains("thread/turns/list is unavailable before first user message")
                || message.contains("ephemeral threads do not support includeTurns")
        })
    }

    /// Cache metadata in both the picker and transcript. Callers refresh the UI after a batch.
    pub(super) fn upsert_agent_picker_thread(
        &mut self,
        thread_id: ThreadId,
        agent_nickname: Option<String>,
        agent_role: Option<String>,
        is_closed: bool,
    ) {
        self.chat_widget.set_collab_agent_metadata(
            thread_id,
            agent_nickname.clone(),
            agent_role.clone(),
        );
        self.agents_mut()
            .upsert(thread_id, agent_nickname, agent_role, is_closed);
        self.restore_discovered_agent(thread_id);
    }

    pub(super) fn record_sub_agent_activity(&mut self, activity: SubAgentActivityDisplay) {
        let id = activity.thread_id;
        self.agents_mut().record_sub_agent_activity(activity);
        self.restore_discovered_agent(id);
    }

    // A late discovery must restore the subscription before the next notification.
    fn restore_discovered_agent(&mut self, thread_id: ThreadId) {
        if let Some(view) = self.view_for_thread(thread_id)
            && matches!(view.parked, Some(ParkedView::Agent))
            && let Some(root) = view.task_root
        {
            self.restore_parked_agents(root);
            if self.threads.thread_event_channels.contains_key(&thread_id) {
                self.app_event_tx.send(AppEvent::ReplayAgentApprovals(root));
            }
        }
    }

    pub(super) fn sync_agent_picker_thread(&mut self, thread_id: ThreadId) {
        if self.agents().pending_approvals.contains(&thread_id) {
            self.refresh_agent_picker();
        } else {
            self.sync_active_agent_label();
        }
    }

    /// Persists the app-server's authoritative ownership flag and updates the active composer.
    pub(super) fn mark_primary_thread_parent_owned(&mut self, thread_id: ThreadId) {
        self.agents_mut().mark_parent_owned(thread_id);
        self.chat_widget.set_parent_owned_thread();
    }

    /// Marks a cached picker thread closed and recomputes the contextual footer label.
    ///
    /// Closing a thread is not the same as removing it: users can still inspect finished agent
    /// transcripts, and the stable next/previous traversal order should not collapse around them.
    pub(super) fn mark_agent_picker_thread_closed(&mut self, thread_id: ThreadId) {
        self.agents_mut().mark_closed(thread_id);
        self.sync_active_agent_label();
    }

    pub(super) async fn refresh_agent_picker_thread_liveness(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> bool {
        let key = app_server.backend_id().thread(thread_id);
        if self.check_thread_owner(key).is_err() {
            return false;
        }
        let existing_entry = self.agents().get(&thread_id).cloned();
        let has_replay_channel = self.threads.thread_event_channels.contains_key(&thread_id);
        match app_server
            .thread_read(thread_id, /*include_turns*/ false)
            .await
        {
            Ok(thread) => {
                let is_parent_owned = thread_blocks_direct_input(&thread);
                let agent_path = source_agent_path(&thread.source);
                let is_running = matches!(
                    thread.status,
                    codex_app_server_protocol::ThreadStatus::Active { .. }
                );
                let is_closed = matches!(
                    thread.status,
                    codex_app_server_protocol::ThreadStatus::NotLoaded
                );
                self.upsert_agent_picker_thread(
                    thread_id,
                    thread.agent_nickname.or_else(|| {
                        existing_entry
                            .as_ref()
                            .and_then(|entry| entry.agent_nickname.clone())
                    }),
                    thread.agent_role.or_else(|| {
                        existing_entry
                            .as_ref()
                            .and_then(|entry| entry.agent_role.clone())
                    }),
                    is_closed,
                );
                if is_parent_owned {
                    self.agents_mut().mark_parent_owned(thread_id);
                }
                self.agents_mut().set_agent_path(thread_id, agent_path);
                self.sync_agent_picker_thread(thread_id);
                if is_running {
                    self.agents_mut().mark_running(thread_id);
                } else {
                    self.agents_mut()
                        .set_running(thread_id, /*is_running*/ false);
                }
                true
            }
            Err(err) => {
                if Self::is_terminal_thread_read_error(&err) && !has_replay_channel {
                    self.agents_mut().remove(thread_id);
                    return false;
                }
                let is_closed = Self::closed_state_for_thread_read_error(
                    &err,
                    existing_entry.as_ref().map(|entry| entry.is_closed),
                );
                if let Some(entry) = existing_entry {
                    self.upsert_agent_picker_thread(
                        thread_id,
                        entry.agent_nickname,
                        entry.agent_role,
                        is_closed,
                    );
                } else {
                    self.upsert_agent_picker_thread(
                        thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
                        is_closed,
                    );
                }
                self.agents_mut()
                    .set_running(thread_id, /*is_running*/ false);
                self.sync_agent_picker_thread(thread_id);
                true
            }
        }
    }

    /// Materializes a live thread into local replay state when the picker knows about it but the
    /// TUI has not cached a local event channel yet.
    ///
    /// Resume-time backfill intentionally avoids creating empty placeholder channels, because those
    /// placeholders make stale `/subagents` entries open blank transcripts. When a user later
    /// selects a still-live discovered thread, attach it on demand with a real resumed snapshot.
    pub(super) async fn attach_live_thread_for_selection(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<bool> {
        self.check_thread_owner(app_server.backend_id().thread(thread_id))?;
        if self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .is_some_and(|channel| channel.archived)
        {
            return Ok(false);
        }
        if !self.should_attach_live_thread_for_selection(thread_id) {
            return Ok(true);
        }

        use crate::app_server_session::ResumeModelSettings;
        let saved_side = self
            .threads
            .side_threads
            .get(&thread_id)
            .is_some_and(|side| side.storage == SideChatStorage::Attached);
        let resume_settings = if saved_side
            && self
                .agents()
                .get(&thread_id)
                .is_some_and(|entry| entry.is_closed)
        {
            ResumeModelSettings::PreserveSideConversation
        } else if saved_side || self.root_thread_id() == Some(thread_id) {
            // Offscreen conversations reattach on selection after a daemon restart.
            ResumeModelSettings::Reconnect
        } else {
            ResumeModelSettings::PreserveExistingThread
        };
        let prepared = super::thread_attachment::prepare(
            app_server,
            &self.local_settings,
            &self.config,
            thread_id,
            resume_settings,
        )
        .await?;
        let archived = matches!(
            &prepared,
            PreparedAttachment::ReplayOnly {
                read_only: Some(crate::chatwidget::ReadOnlyThread::Archived),
                ..
            }
        );
        if self.active_thread_id() == Some(thread_id)
            && matches!(&prepared, PreparedAttachment::Live(_))
        {
            // A new live attachment supersedes the old stream's close notification.
            let _handoff = self.chat_widget.pause_input_for_resume_handoff();
            self.drain_outgoing_thread_events(Some(thread_id)).await;
            self.save_active_thread_state().await;
        }
        let live = self
            .install_thread_attachment(app_server, thread_id, prepared, ChannelMode::ReplaceLive)
            .await;
        self.ensure_thread_channel(thread_id).archived = archived;
        Ok(live)
    }

    pub(super) async fn install_thread_attachment(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        prepared: PreparedAttachment,
        channel_mode: ChannelMode<'_>,
    ) -> bool {
        self.backend_registry
            .observe(app_server.backend_id(), thread_id);
        self.invalidate_thread_view(self.thread_view_key(thread_id));
        let incoming = match channel_mode {
            ChannelMode::ReplaceLive => None,
            ChannelMode::Reuse(updates) => Some(updates),
        };
        let closed = incoming
            .is_some_and(|updates| updates.close == super::thread_attachment::CloseState::Closed);
        let mut external_writer = self
            .threads
            .thread_event_channels
            .get(&thread_id)
            .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::ExternalWriter);
        let (mut session, turns, live_attached) = match prepared {
            PreparedAttachment::Live(started) => {
                if let Some(entry) = self.agents().get(&thread_id).cloned() {
                    self.upsert_agent_picker_thread(
                        thread_id,
                        entry.agent_nickname,
                        entry.agent_role,
                        closed,
                    );
                    self.sync_agent_picker_thread(thread_id);
                }
                if started.blocks_direct_input {
                    self.agents_mut().mark_parent_owned(thread_id);
                }
                (started.session, started.turns, true)
            }
            PreparedAttachment::ReplayOnly {
                thread,
                cwd,
                read_only,
            } => {
                external_writer |=
                    read_only == Some(crate::chatwidget::ReadOnlyThread::ExternalWriter);
                let mut session = self
                    .session_state_for_thread_read(thread_id, &thread, cwd)
                    .await;
                // Reads have no settings. Keep this cached thread's permissions rather than
                // inferring them from the conversation that is currently displayed.
                if let Some(channel) = self.threads.thread_event_channels.get(&thread_id)
                    && let Some(cached) = channel.store.lock().await.session.as_ref()
                {
                    session.confirmed_permissions = cached.confirmed_permissions.clone();
                    session.approval_policy = cached.approval_policy;
                    session.permission_profile = cached.permission_profile.clone();
                    session.active_permission_profile = cached.active_permission_profile.clone();
                    session.approvals_reviewer = cached.approvals_reviewer;
                }
                // `thread/read` can seed replay state, but it does not attach the app-server
                // listener that `thread/resume` establishes, so treat this path as replay-only.
                session.model.clear();
                if external_writer {
                    app_server.freeze_viewed_receipt(thread_id);
                }
                (session, thread.turns, false)
            }
        };
        let live_attached = live_attached
            && !closed
            && !self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_some_and(|channel| channel.archived);
        if self.threads.side_threads.contains_key(&thread_id) {
            session.forked_from_id = None;
            session.fork_parent_title = None;
            session.daybreak_enabled = false;
        }
        // A reattach can discover output missed while the server was disconnected.
        let replay_may_have_output = if self.view_for_thread(thread_id).is_some() {
            match self.threads.thread_event_channels.get(&thread_id) {
                Some(channel) => {
                    let store = channel.store.lock().await;
                    store.replay_may_have_output || store.session.is_none() || store.turns != turns
                }
                None => true,
            }
        } else {
            false
        };
        self.threads.overview.activity.remove(&thread_id);
        let (recap_progress, pending_requests) = if incoming.is_none()
            && live_attached
            && let Some(channel) = self.threads.thread_event_channels.remove(&thread_id)
        {
            let mut store = channel.store.lock().await;
            for turn in &turns {
                if turn.status != TurnStatus::InProgress {
                    store.pending_interactive_replay.forget_turn(&turn.id);
                }
            }
            if let Some(input) = store.input_state.clone() {
                self.threads
                    .input_states
                    .insert(self.thread_view_key(thread_id), input);
            }
            let mut pending_requests = store.pending_replay_requests();
            if channel.history_may_be_incomplete {
                // A request may have been answered while its turn kept running.
                // Accept the server's replay under the same ID after this resume.
                let owner = thread_id.to_string();
                let ledger = &mut self.threads.pending_app_server_requests;
                ledger.retain_replayable_requests(|thread| thread != owner);
                pending_requests.retain(|request| ledger.contains_server_request(request));
                if let Some(dispatched) = self
                    .threads
                    .overview
                    .dispatched_requests
                    .get_mut(&thread_id)
                {
                    dispatched.retain(|entry| matches!(
                        &entry.request,
                        ServerRequest::McpServerElicitationRequest { params, .. }
                            if matches!(params.request, codex_app_server_protocol::McpServerElicitationRequest::UserVerification { .. })
                    ));
                }
            }
            (store.recap_progress(), pending_requests)
        } else {
            Default::default()
        };
        let channel = self.ensure_thread_channel(thread_id);
        if live_attached {
            channel.mark_live();
            channel.history_may_be_incomplete = false;
        } else {
            if external_writer {
                channel.mark_external_writer();
            } else {
                channel.mark_replay_only();
            }
        }
        let mut store = channel.store.lock().await;
        if let Some(settings) = incoming.and_then(|updates| updates.settings.as_ref())
            && let Ok(cwd) = crate::app_server_session::decode_thread_cwd(
                &settings.cwd,
                app_server.path_convention(),
            )
        {
            super::thread_settings::apply_thread_settings_to_session(&mut session, settings, &cwd);
        }
        if let Some(name) = incoming.and_then(|updates| updates.name.as_ref()) {
            session.thread_name.clone_from(name);
        }
        let live_turn = incoming.filter(|updates| updates.turn_changed).map(|_| {
            (
                store.active_turn_id.clone(),
                store.latest_turn_id.clone(),
                store.evicted_active_turn.take(),
                store.active_reasoning_item.clone(),
            )
        });
        store.set_session(session, turns);
        store.rebase_buffer_after_session_refresh();
        for request in pending_requests {
            store.push_request(request);
        }
        if let Some((active, latest, evicted, reasoning)) = live_turn {
            store.active_turn_id = active;
            store.latest_turn_id = latest;
            store.evicted_active_turn = evicted;
            store.active_reasoning_item = reasoning;
        }
        if closed {
            store.clear_active_turn_id();
            store.active_reasoning_item = None;
            store.pending_interrupt_turn_id = None;
        }
        store.replay_may_have_output |= replay_may_have_output;
        store.merge_recap_progress(recap_progress);
        live_attached
    }

    pub(super) async fn select_agent_thread(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        if let Err(error) = self.check_thread_owner(app_server.backend_id().thread(thread_id)) {
            self.add_agents_overview_error(error.to_string());
            return Ok(());
        }
        if self.threads.overview.blocks_open(&thread_id) {
            return Ok(());
        }
        if self
            .threads
            .side_threads
            .get(&thread_id)
            .is_some_and(|side| side.close_request.is_some())
        {
            self.chat_widget.add_info_message(
                "Side chat is still closing. Try again in a moment.".to_string(),
                /*hint*/ None,
            );
            return Ok(());
        }

        if self.active_thread_id() == Some(thread_id)
            && !self.thread_unavailable(thread_id)
            && !self.chat_widget.is_read_only_view()
        {
            return Ok(());
        }
        if !self.can_select_thread() {
            return Ok(());
        }
        if let Some(pane) = self.threads.sidebars.get_mut(&self.sidebar_parent()) {
            pane.agents.pending_link = None;
        }
        let requests = &self.threads.overview.dispatched_requests;
        if let Some(root) = self.root_thread_id()
            && self.agents().get(&thread_id).is_some()
            && requests.contains_key(&thread_id)
        {
            self.replay_agents_overview_requests(app_server, root).await;
        }
        let known_side = self.threads.side_threads.contains_key(&thread_id)
            && self.threads.thread_event_channels.contains_key(&thread_id);
        // The live parent already receives lifecycle notifications while its child has focus.
        let live_parent = (self.side_retention_enabled(tui)
            || self.scrollback_side_chats_enabled())
            && !self.reconnect.offline
            && self.root_thread_id() == Some(thread_id)
            && self.active_side_parent_thread_id() == Some(thread_id)
            && !self.should_attach_live_thread_for_selection(thread_id);
        if !(self.can_select_resident_view(thread_id)
            || known_side
            || live_parent
            || self
                .refresh_agent_picker_thread_liveness(app_server, thread_id)
                .await)
        {
            self.add_agents_overview_error(format!(
                "Agent thread {thread_id} is no longer available."
            ));
            return Ok(());
        }
        let reattaching = self.should_attach_live_thread_for_selection(thread_id)
            || (self.active_thread_id() == Some(thread_id) && self.chat_widget.is_read_only_view());
        let mode = if reattaching {
            match self
                .attach_live_thread_for_selection(app_server, thread_id)
                .await
            {
                Ok(true) => SelectionMode::Live,
                Ok(false) => SelectionMode::ReplayOnly,
                Err(_) if self.threads.thread_event_channels.contains_key(&thread_id) => {
                    SelectionMode::ReplayOnly
                }
                Err(err) => {
                    self.add_agents_overview_error(format!(
                        "Failed to attach to agent thread {thread_id}: {err}"
                    ));
                    return Ok(());
                }
            }
        } else if self
            .agents()
            .get(&thread_id)
            .is_some_and(|entry| entry.is_closed)
        {
            SelectionMode::Closed
        } else {
            SelectionMode::Live
        };
        self.commit_thread_selection(tui, app_server, thread_id, Selection { mode, reattaching })
            .await
    }

    pub(super) fn can_select_thread(&mut self) -> bool {
        if self.reject_pending_permission_root_switch() {
            return false;
        }
        if self.windows_sandbox_blocks_thread_switch() {
            self.chat_widget.add_info_message(
                "Finish Windows sandbox setup before switching threads.".to_string(),
                /*hint*/ None,
            );
            return false;
        }
        true
    }

    pub(super) async fn commit_thread_selection(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        selection: Selection,
    ) -> Result<()> {
        app_server.task_search.cancel();
        let previous_thread_id = self.active_thread_id();
        // A drained completion must leave queued commands with their source.
        let handoff = self.chat_widget.pause_input_for_resume_handoff();
        // Notifications already routed to the active channel must reach the old
        // widget before its transcript state is transferred. Events routed after
        // deactivation are retained separately for that thread.
        // A live same-thread replacement already drained its old queue. On failed
        // reattachment leave a queued close to the normal shutdown/failover handler.
        if previous_thread_id != Some(thread_id) {
            self.drain_outgoing_thread_events(/*reattached*/ None).await;
        }
        self.save_active_thread_state().await;
        drop(handoff);
        let mode =
            if selection.mode == SelectionMode::Live && self.can_select_resident_view(thread_id) {
                self.recap.note_focus_gained();
                self.save_dot_bookmark();
                self.clear_runtime_permission_overrides();
                self.show_resident_thread_view(tui, app_server, thread_id)
                    .await;
                SelectionMode::Live
            } else {
                let Some(mode) = self
                    .replay_selection(tui, app_server, thread_id, selection)
                    .await?
                else {
                    self.chat_widget.maybe_send_next_queued_input();
                    return Ok(());
                };
                mode
            };
        self.finish_thread_selection(tui, previous_thread_id, thread_id, mode)
            .await;
        if previous_thread_id != Some(thread_id) {
            self.refresh_visible_snapshot(app_server);
        }
        Ok(())
    }

    async fn replay_selection(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        selection: Selection,
    ) -> Result<Option<SelectionMode>> {
        let Selection {
            mut mode,
            reattaching,
        } = selection;
        let Some(channel) = self.threads.thread_event_channels.get(&thread_id) else {
            self.add_agents_overview_error(format!(
                "Agent thread {thread_id} is no longer available."
            ));
            return Ok(None);
        };
        let store = Arc::clone(&channel.store);
        let (mut snapshot, truncated, idle) = {
            let store = store.lock().await;
            (
                store.snapshot(),
                store.buffer_truncated,
                store.active_turn_id().is_none(),
            )
        };
        // Reload completed agent history. A running agent may still need buffered deltas
        // that the server has not persisted.
        let attached_side = self
            .threads
            .side_threads
            .get(&thread_id)
            .is_some_and(|side| side.storage == SideChatStorage::Attached);
        let needs_history = truncated
            && mode == SelectionMode::Live
            && (attached_side
                || (idle
                    && self.root_thread_id() != Some(thread_id)
                    && !self.threads.side_threads.contains_key(&thread_id)
                    && self
                        .view_for_thread(thread_id)
                        .is_some_and(|view| view.receives_from(&store))));
        let session_verified = self
            .refresh_snapshot_session_if_needed(
                app_server,
                thread_id,
                mode != SelectionMode::Live,
                needs_history,
                &mut snapshot,
            )
            .await;
        if needs_history && !session_verified {
            self.add_agents_overview_error(format!(
                "Failed to refresh history for thread {thread_id}."
            ));
            return Ok(None);
        }
        if mode == SelectionMode::Live
            && !self.threads.side_threads.contains_key(&thread_id)
            && snapshot.session.as_ref().is_some_and(|session| {
                session
                    .active_permission_profile
                    .as_ref()
                    .is_some_and(|profile| !profile.id.starts_with(':'))
            })
            && !session_verified
        {
            mode = SelectionMode::ReplayOnly;
        }
        let is_replay_only = mode != SelectionMode::Live;
        if reattaching && !is_replay_only && session_verified {
            self.threads.pending_server_profiles.remove(&thread_id);
        }
        // Refresh updates this store in place. Seed the recap from its updated turns.
        let recap_progress = {
            let mut store = store.lock().await;
            if reattaching && let Some(session) = snapshot.session.as_ref() {
                store.session = Some(session.clone());
            }
            store.recap_progress()
        };
        snapshot.input_state = snapshot.input_state.or(self
            .threads
            .input_states
            .remove(&self.thread_view_key(thread_id)));

        self.recap.note_focus_gained();
        let mut recap = recap::RecapState::default();
        recap.prepare_for_selection(
            thread_id,
            recap_progress,
            tui.is_terminal_focused(),
            self.local_settings.tui.auto_recap,
            &self.app_event_tx,
        );

        if is_replay_only && let Some(session) = snapshot.session.as_mut() {
            session.read_only_history = true;
        }
        self.save_dot_bookmark();
        if reattaching && !is_replay_only {
            self.threads
                .overview
                .requested_permission_profiles
                .remove(&thread_id);
        }
        let adopt_settings =
            !is_replay_only && (reattaching || self.active_thread_id() != Some(thread_id));
        if adopt_settings {
            self.clear_runtime_permission_overrides();
        }
        let rendered = self
            .render_thread_snapshot(tui, app_server, thread_id, snapshot, !is_replay_only)
            .await;
        // Rendering can fail to clear the terminal after installing the destination.
        self.recap = recap;
        rendered?;
        if adopt_settings {
            self.adopt_attached_permissions(thread_id);
        }
        if self.threads.dots.saved_views.contains_key(&thread_id) {
            self.app_event_tx
                .send(AppEvent::Dot(crate::dot::Event::RestoreCodingView(
                    thread_id,
                )));
        }
        Ok(Some(mode))
    }

    fn save_dot_bookmark(&mut self) {
        if let Some(previous) = self.active_thread_id()
            && self.threads.dots.memberships.contains_key(
                &self
                    .threads
                    .side_threads
                    .get(&previous)
                    .map_or(previous, |s| s.parent_thread_id),
            )
        {
            let bookmark = self.transcript_bookmark();
            self.threads.dots.saved_views.insert(previous, bookmark);
        }
    }
    pub(super) async fn finish_thread_selection(
        &mut self,
        tui: &tui::Tui,
        previous_thread_id: Option<ThreadId>,
        thread_id: ThreadId,
        mode: SelectionMode,
    ) {
        let is_replay_only = mode != SelectionMode::Live;
        if let Some(old) = previous_thread_id
            && old != thread_id
            && self.threads.abandoned_side_threads.contains(&old)
            && self.threads.side_threads.contains_key(&old)
        {
            self.discard_thread_local_state(old).await;
        }
        if !is_replay_only
            && let Some(message) = self
                .threads
                .side_threads
                .get_mut(&thread_id)
                .and_then(|side| side.opening_message.take())
        {
            self.chat_widget
                .submit_user_message_as_plain_user_turn(message);
        }
        let fullscreen = self.side_retention_enabled(tui);
        if fullscreen || self.scrollback_side_chats_enabled() {
            if self.threads.side_threads.contains_key(&thread_id) {
                self.sidebar_mut().select_chat(thread_id, fullscreen);
                if !fullscreen {
                    self.sync_side_thread_ui();
                }
            } else if fullscreen
                && let Some(sidebar::SidebarContent::Chat(child)) = self
                    .sidebar()
                    .and_then(sidebar::SidebarPane::visible_content)
            {
                self.sidebar_mut().show(
                    sidebar::SidebarContent::Chat(child),
                    sidebar::PaneFocus::Main,
                );
            }
        }
        if is_replay_only
            && self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_none_or(|channel| {
                    !channel.archived
                        && channel.attachment() != ThreadEventAttachment::ExternalWriter
                })
        {
            self.chat_widget.pause_unavailable_thread();
            let message = if mode == SelectionMode::ReplayOnly {
                format!(
                    "Agent thread {thread_id} could not be resumed live. Replaying saved transcript."
                )
            } else {
                format!("Agent thread {thread_id} is closed. Replaying saved transcript.")
            };
            self.chat_widget.add_info_message(message, /*hint*/ None);
        }
        self.refresh_pending_thread_approvals().await;
    }

    pub(super) fn should_attach_live_thread_for_selection(&self, thread_id: ThreadId) -> bool {
        self.agents()
            .get(&thread_id)
            .is_some_and(|entry| entry.is_closed)
            || self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_none_or(|channel| {
                    channel.attachment() != ThreadEventAttachment::Live
                        || channel.history_may_be_incomplete
                })
    }

    pub(super) fn reset_for_thread_switch(&mut self, tui: &mut tui::Tui) -> Result<()> {
        self.reset_transcript_state_after_clear();
        tui.clear_pending_history_lines();
        Ok(tui.clear_for_thread_switch()?)
    }

    pub(super) async fn reset_thread_event_state(&mut self) {
        self.reset_thread_event_state_for(/*destination*/ None)
            .await;
    }

    pub(super) async fn reset_thread_event_state_for(
        &mut self,
        destination: Option<crate::backend_id::ThreadKey>,
    ) -> bool {
        let removed: Vec<_> = self
            .threads
            .side_threads
            .keys()
            .copied()
            .filter(|id| self.threads.abandoned_side_threads.contains(id))
            .collect();
        for id in removed {
            self.discard_thread_local_state(id).await;
        }
        let root_key = self.task_root;
        // Draining the outgoing queue after capturing its settings can open an approval.
        for key in [root_key, self.thread_views.current_key()]
            .into_iter()
            .flatten()
        {
            if let Some(view) = self.thread_views.get_mut(key)
                && !view.can_park()
            {
                view.parked = None;
            }
        }
        let voice_owner = self.voice_owner_thread_id();
        let mut previous_pending = std::mem::take(&mut self.threads.pending_app_server_requests);
        // Move retained tasks' approvals to background routing before clearing request bookkeeping.
        self.threads.prune_parked_stores(&self.thread_views).await;
        let selected = self.selected_backend_id();
        let chat_widget = &self.thread_views.current().chat_widget;
        for (id, channel) in &self.threads.thread_event_channels {
            let requests = self.threads.overview.dispatched_requests.get_mut(id);
            if requests.is_none() && !self.threads.overview.blank_sessions.contains_key(id) {
                continue;
            }
            let mut store = channel.store.lock().await;
            let owner = channel.backend_id.unwrap_or(selected);
            if Some(owner.thread(*id)) != destination
                && channel.attachment() == ThreadEventAttachment::Live
                && !channel.history_may_be_incomplete
                && !(chat_widget.thread_id() == Some(*id) && chat_widget.thread_stream_disconnected)
                && Some(*id) != voice_owner
                && !self.threads.side_threads.contains_key(id)
                && ((destination.is_some()
                    && self
                        .thread_views
                        .owns_parked_view(owner.thread(*id), &channel.store))
                    || (requests.is_some() && !store.buffer_truncated && store.has_parked_turn()))
            {
                if chat_widget.thread_id() == Some(*id)
                    && let Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(turn, _)) =
                        &chat_widget.pending_cloud_status
                {
                    store.parked_cloud_probe = Some(turn.clone());
                }
                self.threads.parked_stores.insert(
                    owner.thread(*id),
                    super::backend_threads::ParkedSubscription::new(Arc::clone(&channel.store)),
                );
            }
            if let Some(requests) = requests {
                for request in store.pending_replay_requests() {
                    if !requests
                        .iter()
                        .any(|pending| pending.request.id() == request.id())
                        && let Some(request) = previous_pending.buffered_request(request)
                    {
                        requests.push(request);
                    }
                }
            }
        }
        if voice_owner.is_some() {
            for (thread_id, channel) in &self.threads.thread_event_channels {
                if Some(*thread_id) != voice_owner
                    && !self.threads.side_threads.contains_key(thread_id)
                {
                    for request in channel.store.lock().await.pending_replay_requests() {
                        previous_pending.resolve_notification(&thread_id.to_string(), request.id());
                    }
                }
            }
        }
        self.threads.thread_event_listener_tasks.retain(|id, task| {
            if Some(*id) == voice_owner
                || self.threads.side_threads.contains_key(id)
                || self.threads.overview.dispatched_requests.contains_key(id)
            {
                true
            } else {
                task.abort();
                false
            }
        });
        self.threads
            .thread_event_channels
            .retain(|id, _| Some(*id) == voice_owner || self.threads.side_threads.contains_key(id));
        let displayed = self.current_displayed_thread_id();
        self.threads
            .overview
            .draft_cloud_environments
            .retain(|id, _| {
                displayed == Some(*id) || self.threads.overview.blank_sessions.contains_key(id)
            });
        self.threads.sidebars.remove(&None);
        self.threads.pending_realtime_speech_replay.clear();
        // A backend switch can reset twice, first while the outgoing view is still selected.
        let replay = destination
            .filter(|key| self.backend_registry.owner(key.thread_id) == Some(key.backend_id))
            .map(|key| key.thread_id);
        self.threads
            .pending_realtime_transcript_replay
            .retain(|id, _| Some(*id) == replay);
        self.threads
            .realtime_replay_order
            .retain(|id| Some(*id) == replay);
        self.threads.pending_server_profiles.clear();
        self.threads.overview.activity.clear();
        let subscribed =
            |key: &crate::backend_id::ThreadKey| {
                destination.is_some()
                    && self.threads.parked_stores.get(key).is_some_and(|parked| {
                        self.thread_views.owns_parked_view(*key, &parked.store)
                    })
            };
        let retain_current = self.thread_views.current_key().filter(subscribed).is_some()
            || (destination.is_some()
                && (self.retains_current_side() || self.chat_widget.cloud_connection_pending()));
        // A running task can keep its subscription without a reusable editor.
        self.threads.agents.pending.clear();
        self.threads
            .agents
            .roots
            .retain(|key, _| self.threads.parked_stores.contains_key(key));
        if !retain_current {
            self.task_root = None;
            self.thread_views.current_mut().parked = None;
            self.thread_views.detach();
        }
        self.retain_views_for_reset(destination.is_some());
        self.startup_events.clear();
        self.reconnect.startup_cloud_losses.clear();
        if voice_owner.is_none() {
            let side_thread_ids: Vec<_> = self.threads.side_threads.keys().copied().collect();
            for thread_id in side_thread_ids {
                if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
                    for request in channel.store.lock().await.pending_replay_requests() {
                        if let Some(request) = previous_pending.buffered_request(request) {
                            let _ = self
                                .threads
                                .pending_app_server_requests
                                .note_buffered_request(&request);
                        }
                    }
                }
            }
        } else {
            self.threads.pending_app_server_requests = previous_pending;
        }
        self.pending_startup_thread_start = false;
        self.pending_server_version_notice = None;
        self.chat_widget.set_pending_thread_approvals(Vec::new());
        self.sync_active_agent_label();
        retain_current
    }

    pub(super) async fn handle_startup_thread_started(
        &mut self,
        app_server: &mut AppServerSession,
        result: Result<AppServerStartedThread>,
    ) -> Result<()> {
        let result = self.accept_primary_session(app_server, result).await;
        let mut startup_losses = std::mem::take(&mut self.reconnect.startup_cloud_losses);
        if !self.pending_startup_thread_start {
            if let Ok(started) = result {
                let thread_id = started.session.thread_id;
                if let Err(err) = app_server.thread_unsubscribe(thread_id).await {
                    tracing::warn!(
                        thread_id = %thread_id,
                        "failed to unsubscribe stale startup thread: {err}"
                    );
                }
                self.threads.overview.unused_startup_thread =
                    Some((app_server.backend_id(), thread_id));
                self.discard_thread_local_state(thread_id).await;
            }
            return Ok(());
        }

        // A refusal proves no thread was created.
        if let Err(error) = &result
            && matches!(
                error.downcast_ref::<TypedRequestError>(),
                Some(TypedRequestError::Server { method, source })
                    if method == "thread/start" && is_server_shutting_down_error(source)
            )
            && self.begin_reconnect_for_rejected_startup()
        {
            return Ok(());
        }

        self.pending_startup_thread_start = false;
        self.chat_widget
            .set_queue_submissions_until_session_configured(/*queue*/ false);
        match result {
            Ok(started) => {
                self.provider_fallback = self
                    .provider_fallback
                    .take()
                    .and_then(|fallback| fallback.confirmed(&started.session));
                self.chat_widget.mark_fresh_task(&started);
                let thread_id = started.session.thread_id;
                if started.task_tools_available {
                    app_server.remember_task_tool_thread(thread_id);
                }
                self.chat_widget
                    .set_task_mentions_enabled(started.task_tools_available);
                self.startup_events.retain(|event| match event {
                    ThreadBufferedEvent::Notification(notification) => matches!(
                        server_notification_thread_target(notification),
                        ServerNotificationThreadTarget::Thread(event_thread_id)
                            if event_thread_id == thread_id
                    ),
                    ThreadBufferedEvent::Request(request) => {
                        server_request_thread_id(request) == Some(thread_id)
                    }
                    ThreadBufferedEvent::HistoryEntryResponse(_)
                    | ThreadBufferedEvent::InterruptFailure(_)
                    | ThreadBufferedEvent::FeedbackSubmission(_) => true,
                });
                let previous_pending =
                    std::mem::take(&mut self.threads.pending_app_server_requests);
                for event in &self.thread_views.current().startup_events {
                    if let ThreadBufferedEvent::Request(request) = event {
                        let retained = previous_pending.buffered_request((**request).clone());
                        #[cfg(test)]
                        let retained = retained.or_else(|| {
                            Some(super::app_server_requests::BufferedServerRequest::new(
                                (**request).clone(),
                                &app_server.request_handle(),
                            ))
                        });
                        if let Some(request) = retained {
                            let _ = self
                                .threads
                                .pending_app_server_requests
                                .note_buffered_request(&request);
                        }
                    }
                }
                if started.blocks_direct_input {
                    self.mark_primary_thread_parent_owned(thread_id);
                }
                // Lifecycle notifications may arrive before the thread/start response.
                if !self.config.ephemeral
                    && !self.startup_events.iter().any(|event| {
                        matches!(event, ThreadBufferedEvent::Notification(notification)
                            if matches!(notification.as_ref(),
                                ServerNotification::TurnStarted(_)
                                    | ServerNotification::ThreadClosed(_)
                                    | ServerNotification::ThreadArchived(_)
                                    | ServerNotification::ThreadDeleted(_)))
                    })
                {
                    self.threads.overview.unused_startup_thread =
                        Some((app_server.backend_id(), thread_id));
                    self.threads
                        .overview
                        .blank_sessions
                        .insert(thread_id, started.clone());
                }
                // A full usage read can finish before thread/start. Apply its cached fallback
                // after attachment but before the initial prompt or queued draft is submitted.
                let recovery_was_pending = self.chat_widget.hold_rate_limit_recovery();
                if self.loader_overrides.user_config_profile.is_none() {
                    self.thread_views
                        .current_mut()
                        .chat_widget
                        .accept_startup_approval_policy(
                            &mut self.config.permissions.approval_policy,
                            started.session.approval_policy,
                        )?;
                }
                self.enqueue_primary_thread_session(started.session, started.turns)
                    .await?;
                if let Some(error) = startup_losses.remove(&(app_server.backend_id(), thread_id)) {
                    self.chat_widget
                        .dispatch_initial_user_message(/*queue*/ true);
                    self.handle_app_server_event(
                        app_server,
                        codex_app_server_client::AppServerEvent::ThreadStreamDisconnected(error),
                    )
                    .await;
                }
                self.apply_backend_banner_fallback(app_server).await;
                if let Some(model) = self.harness_overrides.model.as_deref()
                    && model == self.chat_widget.current_model()
                    && self.chat_widget.has_chatgpt_account()
                    && self.chat_widget.config_ref().model_provider_id == OPENAI_PROVIDER_ID
                    && !self.model_catalog.models().is_empty()
                    && !self
                        .model_catalog
                        .models()
                        .iter()
                        .any(|preset| preset.model == model)
                {
                    self.thread_views.current_mut().chat_widget.add_to_history(history_cell::new_visible_warning_event(format!(
                        "Your ChatGPT model list doesn't include `{model}`. Check the spelling or use /model to choose another model."
                    )));
                }
                if let Some(notice) = self.pending_server_version_notice.take() {
                    self.chat_widget.add_server_version_warning(notice);
                }
                if matches!(
                    app_server.request_handle(),
                    AppServerRequestHandle::Cloud(_)
                ) {
                    // The loss may already be queued while the worker retires its attachment.
                    self.drain_ready_cloud_events(app_server).await;
                    if self.chat_widget.thread_stream_disconnected {
                        self.chat_widget
                            .dispatch_initial_user_message(/*queue*/ true);
                    }
                }
                if !recovery_was_pending {
                    self.chat_widget.finish_rate_limit_recovery();
                }
                self.chat_widget.maybe_send_next_queued_input();
            }
            Err(err) if self.recover_transport_error(&err) => {}
            Err(err) => {
                let warnings = self
                    .transcript_cells
                    .iter()
                    .find_map(|cell| {
                        cell.as_any()
                            .downcast_ref::<history_cell::StartupWarningsCell>()
                    })
                    .filter(|cell| cell.pending_header)
                    .map(|cell| format!("\n\nStartup warnings:\n{}", cell.messages.join("\n")))
                    .unwrap_or_default();
                return Err(color_eyre::eyre::eyre!(
                    "Failed to start a fresh session through the app server: {err}{warnings}"
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn start_fresh_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        start: FreshSessionStart,
        initial_user_message: Option<crate::chatwidget::UserMessage>,
        new_thread_name: Option<String>,
    ) {
        if self.reject_pending_permission_root_switch() {
            if let Some(message) = initial_user_message {
                self.chat_widget.restore_user_message_to_composer(message);
            }
            return;
        }
        self.cancel_cloud_selection();
        self.cancel_cloud_inventory_refresh(app_server).await;
        // Resolve trust before loading defaults and applying explicit permission choices.
        if self.current_displayed_thread_id().is_none() {
            let mut config = self.chat_widget.config_ref().clone();
            let cwd = config.cwd.to_path_buf();
            if let Err(control) = self
                .confirm_directory_trust(
                    tui,
                    app_server,
                    &mut config,
                    &cwd,
                    crate::onboarding::DirectoryTrustOptions::default(),
                    /*startup_draft*/ None,
                )
                .await
            {
                if matches!(control, AppRunControl::Exit(_)) {
                    self.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
                }
                return;
            }
        }
        // Start a fresh in-memory session while preserving resumability via persisted rollout
        // history. If an initial message is provided, `enqueue_primary_thread_session` suppresses it
        // until the new session is configured and any replayed turns have been rendered.
        let interrupted_recovery = self.interrupt_cloud_resume_for_navigation();
        let (session_start_source, mut draft) = match start {
            FreshSessionStart::NewConversation => (
                None,
                Some(StartupDraftPump::for_new_session(
                    tui,
                    &self.local_settings,
                    self.chat_widget.config_ref().cwd.as_path(),
                    self.draft_command_center(tui, new_thread_name.as_deref()),
                )),
            ),
            FreshSessionStart::PreserveCurrentView(source) => (source, None),
        };
        let previous_thread = self.current_displayed_thread_id();
        let prepared = StartupDraftPump::run_during_navigation(
            draft.as_mut(),
            tui,
            Box::pin(self.prepare_fresh_session(app_server, session_start_source)),
        )
        .await;
        match prepared {
            Ok(prepared) => {
                self.reconnect.cloud_resume = None;
                let presentation = if draft.is_some() {
                    ThreadAttachPresentation::FreshWithDraft
                } else {
                    ThreadAttachPresentation::Fresh
                };
                crate::boxed_future!(self.adopt_fresh_session(
                    tui,
                    app_server,
                    prepared,
                    presentation,
                    initial_user_message,
                    new_thread_name,
                ))
                .await;
            }
            Err(err) => {
                self.chat_widget.add_error_message(err.to_string());
                if interrupted_recovery {
                    self.start_cloud_resume(app_server);
                }
                if let Some(message) = initial_user_message {
                    self.chat_widget.restore_user_message_to_composer(message);
                }
            }
        }
        if let Some(draft) = draft {
            let opened_new_session = self.current_displayed_thread_id() != previous_thread;
            draft
                .handoff_after_navigation(tui, &mut self.chat_widget, opened_new_session)
                .await;
        } else {
            tui.frame_requester().schedule_frame();
        }
    }

    pub(super) async fn start_statusline_authoring(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) {
        if self.reconnect.offline {
            self.chat_widget.add_error_message(
                "Reconnect to the app server to create a custom statusline.".into(),
            );
            return;
        }
        let previous_thread_id = self.chat_widget.thread_id();
        self.start_fresh_session(
            tui,
            app_server,
            FreshSessionStart::NewConversation,
            /*initial_user_message*/ None,
            /*new_thread_name*/ None,
        )
        .await;
        let thread_id = self.chat_widget.thread_id();
        if thread_id.is_none() || thread_id == previous_thread_id {
            return;
        }
        let cwd = self.chat_widget.config_ref().cwd.to_path_buf();
        let mut draft = UserMessage::from("Help me build and enable a custom statusline.");
        if let Ok(skills) = app_server
            .skills_list(SkillsListParams {
                cwds: vec![cwd.clone()],
                force_reload: false,
            })
            .await
        {
            if let Some(skill) = skills
                .data
                .iter()
                .find(|entry| entry.cwd == cwd)
                .into_iter()
                .flat_map(|entry| &entry.skills)
                .find(|skill| {
                    skill.enabled
                        && skill.scope == SkillScope::System
                        && skill.name == "create-statusline"
                })
            {
                draft.text =
                    "Use $create-statusline to help me build and enable a custom statusline."
                        .into();
                draft.mention_bindings.push(MentionBinding {
                    sigil: '$',
                    mention: skill.name.clone(),
                    path: skill.path.as_str().to_owned(),
                });
            }
            self.handle_skills_list_response(skills);
        }
        self.chat_widget.restore_user_message_to_composer(draft);
    }

    async fn prepare_fresh_session(
        &mut self,
        app_server: &mut AppServerSession,
        session_start_source: Option<ThreadStartSource>,
    ) -> Result<PreparedFreshSession> {
        let (config, local_settings, mut choices) =
            crate::boxed_future!(self.load_new_session_config(app_server))
                .await
                .map_err(|err| {
                    color_eyre::eyre::eyre!("Failed to read new session defaults: {err}")
                })?;
        let saved_cloud_environment = self
            .preferred_cloud_environment(&local_settings, app_server)
            .await
            .map(|environment| (app_server.backend_id(), environment));
        let cloud_start = match &saved_cloud_environment {
            Some((_, environment)) => CloudThreadStart::Saved(environment.id.clone()),
            None => CloudThreadStart::Project(self.backend_preference_context.local_cwd.as_deref()),
        };
        let selected_profile = self.new_session_permission_selection();
        // A same-directory picker edit supersedes selectors, retaining configured roots and rules.
        if let Some(selection) = &selected_profile {
            choices.apply_permission_selection(selection);
        }
        let (started, thread) = crate::boxed_future!(app_server.start_thread_with_environment(
            crate::session_start::SessionStartConfig {
                local_settings: &local_settings,
                config: &config
            },
            crate::app_server_session::ThreadStartChoices::Launch(&choices),
            session_start_source,
            /*remote_cwd_override*/ None,
            /*selected_profile*/ None,
            cloud_start,
        ))
        .await
        .map_err(|err| {
            color_eyre::eyre::eyre!("Failed to start a fresh session through the app server: {err}")
        })?;
        self.claim_started_thread(app_server, started.session.thread_id)
            .await?;
        if let Some(selection) = selected_profile {
            self.threads
                .overview
                .selected_permission_profiles
                .insert(started.session.thread_id, selection.profile_id);
        }
        Ok(PreparedFreshSession {
            provider_fallback: choices.provider_fallback,
            provider_warning: choices.provider_warning,
            started,
            thread,
            config,
            local_settings,
            saved_cloud_environment,
        })
    }

    pub(super) async fn implement_plan_in_fresh_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        plan: String,
    ) -> Result<()> {
        if self.reject_pending_permission_root_switch() {
            return Ok(());
        }
        self.cancel_cloud_selection();
        self.cancel_cloud_inventory_refresh(app_server).await;
        let prepared = match self
            .prepare_fresh_session(app_server, Some(ThreadStartSource::Clear))
            .await
        {
            Ok(prepared) => prepared,
            Err(err) => {
                self.chat_widget.add_error_message(err.to_string());
                tui.frame_requester().schedule_frame();
                return Ok(());
            }
        };
        let thread_id = prepared.started.session.thread_id;
        let codex_home = app_server.codex_home_path(&prepared.config.codex_home);
        let attachment_path = crate::attachment_files::write_approved_plan(
            app_server,
            codex_home.as_ref(),
            plan.clone(),
        )
        .await
        .map(|path| path.to_string())
        .inspect_err(|err| tracing::debug!(%err, "approved plan attachment unavailable"))
        .ok();
        match app_server
            .thread_prepare_approved_plan(ThreadPrepareApprovedPlanParams {
                thread_id: thread_id.to_string(),
                markdown: plan,
                attachment_path,
            })
            .await
        {
            Ok(prompt) => {
                self.clear_terminal_ui(tui, /*redraw_header*/ false)?;
                self.reset_app_ui_state_after_clear();
                self.adopt_fresh_session(
                    tui,
                    app_server,
                    prepared,
                    ThreadAttachPresentation::Fresh,
                    Some(prompt.into()),
                    /*new_thread_name*/ None,
                )
                .await;
            }
            Err(err) => {
                let _ = app_server.thread_unsubscribe(thread_id).await;
                self.chat_widget
                    .add_error_message(format!("Failed to hand off the approved plan: {err:#}"));
            }
        }
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(super) async fn adopt_fresh_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        prepared: PreparedFreshSession,
        presentation: ThreadAttachPresentation,
        initial_user_message: Option<crate::chatwidget::UserMessage>,
        new_thread_name: Option<String>,
    ) -> bool {
        let PreparedFreshSession {
            provider_fallback,
            provider_warning,
            mut started,
            mut thread,
            config,
            local_settings,
            saved_cloud_environment,
        } = prepared;
        let provider_warning =
            provider_warning.and_then(|warning| warning.confirmed(&config, &started.session));
        // A completed turn can release queued input while draining the outgoing thread.
        let handoff = self.chat_widget.pause_input_for_resume_handoff();
        let source_thread = self.current_displayed_thread_id();
        self.capture_root_for_navigation().await;
        let key = app_server.backend_id().thread(started.session.thread_id);
        self.detach_idle_threads_for_navigation(app_server, key)
            .await;
        self.local_settings = local_settings;
        self.refresh_server_version_overview_notice(CODEX_CLI_VERSION);
        self.config = config;
        self.prepare_fresh_permission_overrides(/*preset*/ None);

        let name_error = if let Some(name) = new_thread_name {
            match app_server
                .thread_set_name(started.session.thread_id, name.clone())
                .await
            {
                Ok(()) => {
                    thread.name = Some(name.clone());
                    started.session.thread_name = Some(name);
                    // A concurrent overview read may still return the unnamed thread.
                    // Replay the acknowledgement just like a subsequent rename.
                    self.track_agents_overview_notification(
                        &ServerNotification::ThreadNameUpdated(ThreadNameUpdatedNotification {
                            thread_id: started.session.thread_id.to_string(),
                            thread_name: thread.name.clone(),
                        }),
                    );
                    None
                }
                Err(err) => Some(format!("Failed to name the new session: {err}")),
            }
        } else {
            None
        };
        let thread_id = started.session.thread_id;
        let (account, account_error) = if self.model_catalog.provider_account_may_have_changed()
            || started.session.model_provider_id != self.chat_widget.quota_provider_id()
        {
            match app_server.read_thread_account(&started.session).await {
                Ok(account) => (Some(account), None),
                Err(err) => (Some(SessionAccount::default()), Some(err)),
            }
        } else {
            (None, None)
        };
        if !self.config.ephemeral {
            self.threads
                .overview
                .blank_sessions
                .insert(thread_id, started.clone());
        }
        let provider_fallback =
            provider_fallback.and_then(|fallback| fallback.confirmed(&started.session));
        let attached = self
            .replace_chat_widget_with_account(
                tui,
                started,
                presentation,
                initial_user_message,
                account,
                source_thread,
            )
            .await;
        drop(handoff);
        if let Err(err) = attached {
            if self.current_displayed_thread_id() == source_thread {
                self.chat_widget.maybe_send_next_queued_input();
            }
            self.threads.overview.blank_sessions.remove(&thread_id);
            self.chat_widget.add_error_message(format!(
                "Failed to attach to fresh app-server thread: {err}"
            ));
            false
        } else {
            self.provider_fallback = provider_fallback;
            self.finish_model_discovery(provider_warning);
            if let Some(environment) = saved_cloud_environment {
                self.threads
                    .overview
                    .draft_cloud_environments
                    .insert(thread_id, environment);
            }
            self.show_started_task(thread_id, *thread);
            if let Some(err) = name_error {
                self.chat_widget.add_error_message(err);
            }
            if let Some(err) = account_error {
                self.chat_widget.add_error_message(format!(
                    "Could not load account details for this chat: {err}"
                ));
            }
            true
        }
    }

    pub(super) async fn replace_chat_widget_with_app_server_thread(
        &mut self,
        tui: &mut tui::Tui,
        started: AppServerStartedThread,
        presentation: ThreadAttachPresentation,
        initial_user_message: Option<crate::chatwidget::UserMessage>,
    ) -> Result<()> {
        self.replace_chat_widget_with_account(
            tui,
            started,
            presentation,
            initial_user_message,
            /*account*/ None,
            /*source_thread*/ None,
        )
        .await
    }

    pub(super) async fn drain_outgoing_thread_events(&mut self, reattached: Option<ThreadId>) {
        while let Some(event) = self.pop_active_thread_event() {
            if let Some(id) = reattached
                && self.pending_shutdown_exit_thread_id != Some(id)
                && let ThreadBufferedEvent::Notification(notification) = &event
                && matches!(notification.as_ref(), ServerNotification::ThreadClosed(closed) if closed.thread_id == id.to_string())
            {
                continue;
            }
            self.handle_thread_event_now_recovering_file_changes(event)
                .await;
        }
    }

    pub(super) fn apply_session_account(
        &mut self,
        init: &mut crate::chatwidget::ChatWidgetInit,
        account: SessionAccount,
    ) {
        self.account_email_request_id = None;
        self.feedback_audience = account.feedback_audience();
        init.has_chatgpt_account = account.has_chatgpt_account();
        init.has_codex_backend_auth = init.has_chatgpt_account;
        init.requires_openai_auth = account.requires_openai_auth;
        init.status_account_display = account.display;
        init.initial_plan_type = account.plan;
    }

    pub(super) async fn replace_chat_widget_with_account(
        &mut self,
        tui: &mut tui::Tui,
        started: AppServerStartedThread,
        presentation: ThreadAttachPresentation,
        initial_user_message: Option<crate::chatwidget::UserMessage>,
        account: Option<SessionAccount>,
        source_thread: Option<ThreadId>,
    ) -> Result<()> {
        // Initial messages are for freshly attached primary threads only. Thread switches and
        // resume/fork flows pass `None` so they cannot replay old history and then auto-submit a new
        // user turn by accident.
        let new_visit = self.root_thread_id() != Some(started.session.thread_id);
        if !matches!(
            presentation,
            ThreadAttachPresentation::SessionLineageAfterClear
        ) {
            self.drain_outgoing_thread_events(/*reattached*/ None).await;
        }
        if let Some(thread_id) = source_thread
            && (self
                .threads
                .overview
                .blank_sessions
                .contains_key(&thread_id)
                || self.chat_widget.has_unsent_input()
                || self.chat_widget.needs_question_answer_history())
            && let Some(input) = self.chat_widget.capture_thread_input_state()
        {
            self.threads
                .input_states
                .insert(self.thread_view_key(thread_id), input);
        }
        self.save_active_thread_state().await;
        self.park_dot();
        self.refresh_transcript_document_links();
        tui.clear_pending_history_lines();
        let docked_resume = matches!(
            presentation,
            ThreadAttachPresentation::SessionLineage
                | ThreadAttachPresentation::SessionLineageAfterClear
        ) && self.docked_task_opening(tui);
        // Replayed approvals need the same first-frame input quarantine as startup.
        self.startup_protected_input_boundary |= docked_resume;
        let preserve_screen =
            docked_resume || matches!(presentation, ThreadAttachPresentation::FreshWithDraft);
        let presentation = match presentation {
            ThreadAttachPresentation::FreshAfterClear => ThreadAttachPresentation::Fresh,
            ThreadAttachPresentation::SessionLineageAfterClear => {
                ThreadAttachPresentation::SessionLineage
            }
            ThreadAttachPresentation::FreshWithDraft => {
                tui.defer_thread_switch_clear();
                presentation
            }
            ThreadAttachPresentation::Fresh | ThreadAttachPresentation::SessionLineage => {
                if !docked_resume {
                    tui.clear_for_thread_switch()?;
                }
                presentation
            }
        };
        self.pending_thread_switch_resets += 1;
        self.app_event_tx.send(if preserve_screen {
            AppEvent::ResetTranscriptForThreadSwitchPreservingScreen
        } else {
            AppEvent::ResetTranscriptForThreadSwitch
        });
        let destination = self.selected_backend_id().thread(started.session.thread_id);
        let retained_source = self.reset_thread_event_state_for(Some(destination)).await;
        if started.session.forked_from_id.is_some() {
            // Preserve the directory transition's existing restrictions, but never replay
            // a launch or session choice as an override on the child's first turn.
            self.runtime_permission_profile_override = self
                .runtime_permission_profile_override
                .take()
                .filter(|profile| {
                    profile.turn_override == RuntimePermissionProfileTurnOverride::Preserve
                });
            self.runtime_approval_policy_override =
                self.runtime_approval_policy_override.filter(|policy| {
                    matches!(policy, RuntimeApprovalPolicyOverride::Restored(_))
                        || policy.policy() == started.session.approval_policy
                });
            self.runtime_approvals_reviewer_override = self
                .runtime_approvals_reviewer_override
                .filter(|reviewer| *reviewer == started.session.approvals_reviewer);
        }
        let mut init = self.chatwidget_init_for_forked_or_resumed_thread(
            tui,
            self.config.clone(),
            initial_user_message,
        );
        if let Some(account) = account {
            self.apply_session_account(&mut init, account);
        }
        if retained_source {
            self.install_thread_widget(
                started.session.thread_id,
                init,
                Some(&started.session),
                /*task_root*/ None,
                /*retain_previous*/ true,
            );
            self.thread_views.detach();
        } else {
            self.replace_chat_widget_for_session(
                ChatWidget::new_with_app_event(init),
                Some(&started.session),
                /*thread_id*/ None,
            );
        }
        self.reset_transcript_state_after_clear();
        if matches!(
            presentation,
            ThreadAttachPresentation::Fresh | ThreadAttachPresentation::FreshWithDraft
        ) {
            self.chat_widget.mark_fresh_task(&started);
            // FreshWithDraft inherits its provisional replay at the handoff.
            if matches!(presentation, ThreadAttachPresentation::Fresh) {
                self.chat_widget
                    .empty_state_animation
                    .borrow_mut()
                    .start_fresh();
            }
        }
        self.chat_widget
            .set_task_mentions_enabled(started.task_tools_available);
        self.chat_widget
            .note_rendered_width(tui.terminal.last_known_screen_size.width);
        if started.blocks_direct_input {
            self.mark_primary_thread_parent_owned(started.session.thread_id);
        }
        let thread_id = started.session.thread_id;
        self.enqueue_primary_thread_session_with_presentation(
            started.session,
            started.turns,
            presentation,
        )
        .await?;
        self.queue_thread_replay_finished(thread_id);
        if new_visit {
            self.statusline_metrics.begin_visit();
        }
        Ok(())
    }

    /// Fetches all loaded threads from the app server and registers descendants of the primary
    /// thread in the navigation cache and chat widget metadata.
    ///
    /// Called when opening the `/subagents` picker and after resuming a thread so that the picker and
    /// keyboard navigation are pre-populated even if the TUI did not witness the original spawn
    /// events. Fresh and forked threads cannot have pre-existing descendants.
    ///
    /// The loaded-thread list is fetched in full (no pagination) and the spawn tree is walked
    /// by `find_loaded_subagent_threads`. Each discovered subagent is registered via
    /// `upsert_agent_picker_thread`, which writes to both `AgentNavigationState` and the
    /// `ChatWidget` metadata map.
    pub(super) async fn backfill_loaded_subagent_threads(
        &mut self,
        app_server: &mut AppServerSession,
    ) -> LoadedSubagentBackfill {
        let Some(root_thread_id) = self.root_thread_id() else {
            return LoadedSubagentBackfill::default();
        };

        let loaded_thread_ids = match app_server
            .thread_loaded_list(ThreadLoadedListParams {
                cursor: None,
                limit: None,
            })
            .await
        {
            Ok(response) => response.data,
            Err(err) => {
                tracing::warn!(%err, "failed to list loaded threads for subagent backfill");
                return LoadedSubagentBackfill::default();
            }
        };

        let mut threads = Vec::new();
        let mut had_read_error = false;
        for thread_id in loaded_thread_ids {
            let Ok(thread_id) = ThreadId::from_string(&thread_id) else {
                tracing::warn!("ignoring loaded thread with invalid id during subagent backfill");
                continue;
            };

            if thread_id == root_thread_id {
                continue;
            }

            match app_server
                .thread_read(thread_id, /*include_turns*/ false)
                .await
            {
                Ok(thread) => threads.push(thread),
                Err(err) => {
                    had_read_error = true;
                    tracing::warn!(thread_id = %thread_id, %err, "failed to read loaded thread");
                }
            }
        }

        let mut refreshed_thread_ids = HashSet::new();
        for thread in find_loaded_subagent_threads(threads, root_thread_id) {
            let key = app_server.backend_id().thread(thread.thread_id);
            if self.claim_thread_owner(key).is_err() {
                continue;
            }
            self.confirm_sidebar_agent(root_thread_id, thread.thread_id);
            let agent_path = thread.agent_path;
            let has_live_channel = self
                .threads
                .thread_event_channels
                .get(&thread.thread_id)
                .is_some_and(|channel| channel.attachment() == ThreadEventAttachment::Live);
            let is_closed = !has_live_channel && thread.is_closed;
            if thread.blocks_direct_input {
                self.agents_mut().mark_parent_owned(thread.thread_id);
            }
            self.upsert_agent_picker_thread(
                thread.thread_id,
                thread.agent_nickname,
                thread.agent_role,
                is_closed,
            );
            self.agents_mut()
                .set_agent_path(thread.thread_id, agent_path);
            // A live channel can have an empty store after a successful spawn. Only apply server
            // status for channels that would otherwise need another liveness read.
            if !has_live_channel {
                if thread.is_running {
                    self.agents_mut().mark_running(thread.thread_id);
                } else {
                    self.agents_mut()
                        .set_running(thread.thread_id, /*is_running*/ false);
                }
                refreshed_thread_ids.insert(thread.thread_id);
            }
        }
        self.refresh_agent_picker();

        LoadedSubagentBackfill {
            completed: !had_read_error,
            refreshed_thread_ids,
        }
    }

    /// Returns the adjacent thread id for keyboard navigation, backfilling from the server if the
    /// local cache has no neighbor.
    ///
    /// Tries the fast path first: ask `AgentNavigationState` directly. If it returns `None` (no
    /// adjacent entry exists, typically because the cache was never populated with remote
    /// subagents), performs a full `backfill_loaded_subagent_threads` and retries. This ensures the
    /// first next/previous keypress in a resumed remote session discovers subagents on demand
    /// without requiring the user to wait for a proactive fetch.
    pub(super) async fn adjacent_thread_id_with_backfill(
        &mut self,
        app_server: &mut AppServerSession,
        direction: AgentNavigationDirection,
    ) -> Option<ThreadId> {
        let current_thread = self.current_displayed_thread_id();
        if let Some(thread_id) = self.agents().adjacent_thread_id(current_thread, direction) {
            return Some(thread_id);
        }

        if self.task_root.is_none() || self.agents().backfilled {
            return None;
        }

        if self
            .backfill_loaded_subagent_threads(app_server)
            .await
            .completed
        {
            self.agents_mut().backfilled = true;
        }
        self.agents()
            .adjacent_thread_id(self.current_displayed_thread_id(), direction)
    }

    pub(super) async fn resume_target_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        target_session: SessionTarget,
    ) -> Result<AppRunControl> {
        if let Err(error) = target_session.ensure_backend(app_server.backend_id()) {
            self.add_session_picker_error(error.to_string());
            return Ok(AppRunControl::Continue);
        }
        if self.ignore_same_thread_resume(&target_session) {
            self.threads
                .overview
                .hidden_threads
                .remove(&target_session.thread_id);
            if self.agents_overview.workspace.is_open() {
                self.focus_workspace_composer(tui);
            }
            self.repaint_agents_overview();
            tui.frame_requester().schedule_frame();
            return Ok(AppRunControl::Continue);
        }
        self.attach_task_root(tui, app_server, target_session).await
    }

    /// Attach a target from this server even if it is already displayed as a child.
    pub(super) async fn attach_task_root(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        target_session: SessionTarget,
    ) -> Result<AppRunControl> {
        if self.windows_sandbox_blocks_thread_switch() {
            self.chat_widget.add_info_message(
                "Finish Windows sandbox setup before switching threads.".to_string(),
                /*hint*/ None,
            );
            return Ok(AppRunControl::Continue);
        }

        if self.reject_pending_permission_root_switch() {
            return Ok(AppRunControl::Continue);
        }
        self.cancel_cloud_selection();
        let key = target_session.backend_id.thread(target_session.thread_id);
        if let Some(control) = self
            .select_loaded_root(tui, app_server, key, /*from_picker*/ true)
            .await?
        {
            return Ok(control);
        }
        self.cancel_cloud_inventory_refresh(app_server).await;
        let interrupted_recovery = self.interrupt_cloud_resume_for_navigation();
        let prepared = match self
            .prepare_target_session(
                tui,
                app_server,
                &target_session,
                if self.chat_widget.is_agent_turn_running() {
                    super::resume_preparation::ResumeSource::DuringTurn
                } else {
                    super::resume_preparation::ResumeSource::Active
                },
            )
            .await
        {
            Ok(prepared) => prepared,
            Err(control) => {
                if interrupted_recovery {
                    self.start_cloud_resume(app_server);
                }
                return Ok(control);
            }
        };
        self.reconnect.cloud_resume = None;
        self.activate_prepared_session(tui, app_server, prepared)
            .await
    }

    pub(super) async fn activate_prepared_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        prepared: super::resume_preparation::PreparedResume,
    ) -> Result<AppRunControl> {
        if prepared.backend_id != app_server.backend_id() {
            self.add_session_picker_error(crate::backend_id::FOREIGN_SESSION.to_string());
            return Ok(AppRunControl::Continue);
        }
        let handoff = self.chat_widget.pause_input_for_resume_handoff();
        let _handoff = self.prepare_resume_handoff(tui, handoff).await?;
        crate::boxed_future!(self.activate_prepared_session_after_clear(
            tui,
            app_server,
            prepared,
            ResumeOrigin::Manual
        ))
        .await
    }

    pub(super) async fn prepare_resume_handoff(
        &mut self,
        tui: &mut tui::Tui,
        handoff: std::sync::Arc<()>,
    ) -> Result<std::sync::Arc<()>> {
        self.drain_outgoing_thread_events(/*reattached*/ None).await;
        // A docked open keeps the outgoing frame until the synchronized destination draw.
        if !self.docked_task_opening(tui)
            && let Err(error) = tui.clear_for_thread_switch()
        {
            drop(handoff);
            self.chat_widget.maybe_send_next_queued_input();
            return Err(error.into());
        }
        Ok(handoff)
    }

    pub(super) async fn activate_prepared_session_after_clear(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        prepared: super::resume_preparation::PreparedResume,
        origin: ResumeOrigin,
    ) -> Result<AppRunControl> {
        let switched_backend = origin == ResumeOrigin::BackendSwitch;
        let super::resume_preparation::PreparedResume {
            backend_id,
            config: resume_config,
            local_settings,
            thread: resumed,
            view,
            restored_blank_session,
        } = prepared;
        debug_assert_eq!(backend_id, app_server.backend_id());
        let resumed_thread_id = resumed.session.thread_id;
        self.backend_registry.observe(backend_id, resumed_thread_id);
        let has_resumed_mode = resumed.session.collaboration_mode.is_some();
        let was_reconnecting = !switched_backend && self.chat_widget.thread_stream_disconnected;
        let owned_channel = self
            .threads
            .thread_event_channels
            .get(&resumed_thread_id)
            .filter(|channel| channel.backend_id.is_none_or(|owner| owner == backend_id));
        let same_thread =
            !switched_backend && self.chat_widget.thread_id() == Some(resumed_thread_id);
        let refreshing_history = same_thread
            && !was_reconnecting
            && owned_channel.is_some_and(|channel| channel.history_may_be_incomplete);
        let mut retained_input = (same_thread
            && owned_channel.is_some()
            && (refreshing_history
                || was_reconnecting
                || self.chat_widget.is_read_only_view()
                || self.chat_widget.has_provider_error()))
        .then(|| {
            self.thread_views
                .current_mut()
                .chat_widget
                .capture_thread_input_state()
        })
        .flatten();
        let mut confirmed_message_ids =
            super::thread_events::confirmed_user_message_ids(&resumed.turns, std::iter::empty());
        if let Some(channel) = owned_channel {
            let store = channel.store.lock().await;
            confirmed_message_ids.extend(super::thread_events::confirmed_user_message_ids(
                &store.turns,
                store.buffer.iter(),
            ));
        }
        // A backend switch has already parked the outgoing inputs.
        if !switched_backend {
            let displayed_thread_id = self.current_displayed_thread_id();
            for (id, channel) in &self.threads.thread_event_channels {
                if Some(*id) != displayed_thread_id
                    && channel.backend_id.is_none_or(|owner| owner == backend_id)
                    && let Some(input) = channel.store.lock().await.input_state.clone()
                {
                    self.threads
                        .input_states
                        .insert(backend_id.thread(*id), input);
                }
            }
            if displayed_thread_id != Some(resumed_thread_id)
                && let Some(id) = displayed_thread_id
                && self
                    .backend_registry
                    .owner(id)
                    .is_none_or(|owner| owner == backend_id)
                && let Some(input) = self.chat_widget.capture_thread_input_state()
            {
                self.threads
                    .input_states
                    .insert(backend_id.thread(id), input);
            }
        }
        if !switched_backend {
            self.capture_root_for_navigation().await;
        }
        let key = app_server.backend_id().thread(resumed_thread_id);
        if let Some(input) = retained_input
            .as_mut()
            .or_else(|| self.threads.input_states.get_mut(&key))
        {
            input.reconcile_reopened_queue(resumed.turns.iter());
        }
        self.detach_idle_threads_for_navigation(app_server, key)
            .await;
        self.local_settings = local_settings;
        self.refresh_server_version_overview_notice(CODEX_CLI_VERSION);
        self.config = resume_config;
        if view.is_interactive() {
            self.clear_runtime_permission_overrides();
        }
        tui.set_notification_settings(
            self.local_settings.tui.notification_settings.method,
            self.local_settings.tui.notification_settings.condition,
        );
        self.file_search
            .update_search_dir(self.config.cwd.to_path_buf());
        match self
            .replace_chat_widget_with_app_server_thread(
                tui,
                resumed,
                ThreadAttachPresentation::SessionLineageAfterClear,
                /*initial_user_message*/ None,
            )
            .await
        {
            Ok(()) => {
                let channel = self.ensure_thread_channel(resumed_thread_id);
                channel.history_may_be_incomplete = false;
                self.remember_attached_host_project(app_server);
                if view.is_interactive() && self.scrollback_side_chats_enabled() {
                    self.refresh_saved_chats(app_server, resumed_thread_id);
                }
                let resumed_turn_running = view.is_interactive()
                    && self
                        .active_turn_id_for_thread(resumed_thread_id)
                        .await
                        .is_some();
                let preserve_in_flight_turn = resumed_turn_running;
                if switched_backend && !restored_blank_session {
                    self.threads
                        .overview
                        .blank_sessions
                        .remove(&resumed_thread_id);
                }
                let keep_blank_settings = self
                    .threads
                    .overview
                    .blank_sessions
                    .contains_key(&resumed_thread_id);
                if let Some(mut input) = retained_input.or(self
                    .threads
                    .input_states
                    .remove(&backend_id.thread(resumed_thread_id)))
                {
                    // A successful resume is the authority for clearing the old rejection.
                    input.provider_error = None;
                    if !restored_blank_session {
                        self.chat_widget
                            .update_input_collaboration_mode(&mut input, has_resumed_mode);
                    }
                    // A saved draft includes model settings, so apply newer server settings after
                    // restoring input for retained blank sessions.
                    let pending_settings = keep_blank_settings
                        .then(|| input.pending_thread_settings.take())
                        .flatten();
                    // Only sessions that attempted automatic Cloud recovery support idle probes.
                    let check_reopened_turn = input.reconnect_pending && resumed_turn_running;
                    let reconcile_input = refreshing_history
                        || !input.pending_steers.is_empty()
                        || input.has_unconfirmed_messages();
                    let reconnect_pending = input.reconnect_pending;
                    if reconcile_input {
                        input.reconcile_confirmed_messages(&confirmed_message_ids);
                        input.reconnect_pending |= refreshing_history || !resumed_turn_running;
                    }
                    if refreshing_history
                        || reconnect_pending
                        || (reconcile_input && view.is_interactive() && !resumed_turn_running)
                    {
                        self.chat_widget
                            .restore_reconnected_input(Some(input), &confirmed_message_ids);
                    } else {
                        self.chat_widget.restore_thread_input_state(
                            Some(input),
                            ThreadInputStateRestoreMode {
                                preserve_in_flight_turn,
                            },
                        );
                    }
                    if check_reopened_turn
                        && (self.chat_widget.needs_cloud_receipt_scan()
                            || self.chat_widget.has_queued_follow_up_messages())
                    {
                        self.ensure_cloud_idle_check(app_server, resumed_thread_id);
                    }
                    if let Some(settings) = pending_settings {
                        self.chat_widget.on_thread_settings_updated(settings);
                    }
                    if was_reconnecting && view.is_interactive() {
                        self.chat_widget.maybe_send_next_queued_input();
                    }
                }
                if switched_backend && view.is_interactive() {
                    self.reconcile_local_permissions().await;
                }
                view.apply(self, resumed_thread_id);
                self.finish_selected_search(resumed_thread_id);
                if self.agents_overview.workspace.is_open() {
                    self.focus_workspace_composer(tui);
                    self.repaint_agents_overview();
                }
                self.backfill_loaded_subagent_threads(app_server).await;
                if view.is_interactive() {
                    self.replay_agents_overview_requests(app_server, resumed_thread_id)
                        .await;
                }
                if view.is_interactive() {
                    self.resume_welcome(app_server, resumed_thread_id).await;
                    self.maybe_prompt_resume_paused_goal_after_resume(
                        app_server,
                        resumed_thread_id,
                    )
                    .await;
                    if self
                        .active_turn_id_for_thread(resumed_thread_id)
                        .await
                        .is_none()
                    {
                        self.chat_widget.maybe_send_next_queued_input();
                    }
                }
            }
            Err(err) => return Err(err),
        }

        Ok(AppRunControl::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_state_for_thread_read_error_preserves_live_state_without_cache_on_transient_error() {
        let err = color_eyre::eyre::eyre!(
            "thread/read failed during TUI session lookup: thread/read transport error: broken pipe"
        );

        assert!(!App::closed_state_for_thread_read_error(
            &err, /*existing_is_closed*/ None
        ));
    }

    #[test]
    fn closed_state_for_thread_read_error_marks_terminal_uncached_threads_closed() {
        let err = color_eyre::eyre::eyre!(
            "thread/read failed during TUI session lookup: thread/read failed: thread not loaded: thr_123"
        );

        assert!(App::closed_state_for_thread_read_error(
            &err, /*existing_is_closed*/ None
        ));
    }

    #[test]
    fn include_turns_fallback_detection_handles_unmaterialized_and_ephemeral_threads() {
        let unmaterialized = color_eyre::eyre::eyre!(
            "thread/read failed during TUI session lookup: thread/read failed: thread thr_123 is not materialized yet; includeTurns is unavailable before first user message"
        );
        let ephemeral = color_eyre::eyre::eyre!(
            "thread/read failed during TUI session lookup: thread/read failed: ephemeral threads do not support includeTurns"
        );

        assert!(App::can_fallback_from_include_turns_error(&unmaterialized));
        assert!(App::can_fallback_from_include_turns_error(&ephemeral));
    }
}
