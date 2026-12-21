//! Selection of a conversation that is still attached to its original event stream.
//!
//! A retained view owns the live widget and its transcript. Selecting it transfers
//! terminal-wide state and repaints the retained cells. Cold attachments still replay
//! a snapshot. The weak store reference prevents a new subscription for the same
//! server thread from accidentally reusing its predecessor's view.

use super::thread_views::ThreadView;
use super::*;
use crate::backend_id::ThreadKey;
use crate::streaming::commit_tick::CommitTickScope;

enum WidgetSelection {
    Replace(Box<ChatWidget>, Option<ThreadId>),
    Install(ThreadKey),
    Select(ThreadKey),
}

impl App {
    fn live_thread_view(&self, thread_id: ThreadId) -> Option<&ThreadView> {
        let key = self.thread_view_key(thread_id);
        let view = self.thread_views.get(key)?;
        let channel = self.threads.thread_event_channels.get(&thread_id)?;
        // Native Cloud admits turns only on the worker's selected stream.
        // Selecting a conversation there must also activate its backend attachment.
        if !view.receives_from(&channel.store)
            || view.chat_widget.thread_params_mode == crate::ThreadParamsMode::Cloud
            || self.reconnect.offline
            || self.pending_thread_switch_resets != 0
            || self.should_attach_live_thread_for_selection(thread_id)
            || channel.archived
            || !view.chat_widget.has_retainable_thread(thread_id)
        {
            return None;
        }
        // A custom subagent permission definition is verified by thread/resume.
        if self.root_thread_id() != Some(thread_id)
            && !self.threads.side_threads.contains_key(&thread_id)
            && view
                .chat_widget
                .config_ref()
                .permissions
                .active_permission_profile()
                .is_some_and(|profile| !profile.id.starts_with(':'))
        {
            return None;
        }
        Some(view)
    }

    pub(super) fn can_park_view(&self, thread_id: ThreadId) -> bool {
        self.live_thread_view(thread_id)
            .is_some_and(ThreadView::can_park)
    }

    pub(super) fn can_select_resident_view(&self, thread_id: ThreadId) -> bool {
        let Some(view) = self.live_thread_view(thread_id) else {
            return false;
        };
        let Some(previous) = self.thread_views.current_key() else {
            return false;
        };
        if previous.thread_id == thread_id || self.chat_widget.may_receive_realtime_transcripts() {
            return false;
        }
        // Preferences and account details can change while another thread is
        // focused. Reinitialize widgets built against superseded client settings.
        view.chat_widget.local_settings == self.local_settings
            && view.chat_widget.config_ref().config_layer_stack == self.config.config_layer_stack
            && !view.chat_widget.needs_config_rebuild
            && view.matches_backend_config(&self.config)
            && view.matches_account(&self.chat_widget)
            && self.has_compatible_model_catalog(&view.chat_widget)
    }

    pub(super) fn has_compatible_model_catalog(&self, widget: &ChatWidget) -> bool {
        let scoped = widget.daybreak_uses_api_key_auth();
        scoped == self.chat_widget.daybreak_uses_api_key_auth()
            && (widget.model_catalog().shares_cache(&self.model_catalog)
                || widget.model_catalog().provider() == self.model_catalog.provider())
            && (!scoped || widget.session_cwd() == self.chat_widget.session_cwd())
    }

    pub(super) async fn show_resident_thread_view(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let key = self.thread_view_key(thread_id);
        let retain_previous = self.prepare_view_for_selection(tui, thread_id);
        // An agent editor reused within this task may last have been opened independently.
        let task_root = self.task_root;
        if let Some(view) = self.thread_views.get_mut(key) {
            view.task_root = task_root;
        }
        self.switch_resident_view(tui, key, retain_previous);
        self.finish_resident_selection(tui, app_server, thread_id)
            .await;
    }

    pub(super) fn switch_resident_view(
        &mut self,
        tui: &mut tui::Tui,
        key: ThreadKey,
        retain_previous: bool,
    ) {
        let previous = self.thread_views.current_key();
        let same_backend = self.selected_backend_id() == key.backend_id;
        let presented = self
            .prepare_screen_for_selection(tui, key.thread_id)
            .then(|| std::mem::take(&mut self.conversation_frame));
        self.select_loaded_view(key);
        // Access programs for API keys and command-backed providers are checked per thread,
        // even when two editors share a provider and working directory.
        let widget = &mut self.thread_views.current_mut().chat_widget;
        if same_backend && !widget.daybreak_uses_api_key_auth() {
            widget.refresh_retained_model_catalog(Arc::clone(&self.model_catalog));
        }
        self.model_catalog = widget.model_catalog();
        if let Some(frame) = presented {
            self.conversation_frame = frame;
        }
        if !retain_previous && let Some(previous) = previous {
            self.thread_views.remove(previous);
        }
    }

    pub(super) async fn finish_resident_selection(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        let progress = self.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .recap_progress();
        self.thread_views.current_mut().recap.prepare_for_selection(
            thread_id,
            progress,
            tui.is_terminal_focused(),
            self.local_settings.tui.auto_recap,
            &self.app_event_tx,
        );
        self.threads
            .input_states
            .remove(&self.thread_view_key(thread_id));
        self.prepare_focused_widget(tui, app_server, thread_id);
        self.scrollback_has_older_history = app_server.has_older_history(thread_id);
        self.resume_visible_history(app_server, thread_id);
        self.startup_protected_input_boundary = true;
        self.resume_thread_view_events().await;
        self.restore_thread_rename();
        self.adopt_attached_permissions(thread_id);
        self.refresh_status_line();

        self.overlay = None;
        self.cancel_pending_key_chord();
        self.threads.turn_tips.dismiss();
        tui.clear_pending_history_lines();
        if !tui.is_owned_screen() {
            tui.defer_thread_switch_clear();
            self.backtrack_render_pending = true;
        }
        if self.chooser_focus().is_some() {
            self.refresh_sidebar_files(app_server, thread_id).await;
        }
        tui.frame_requester().schedule_frame();
    }

    pub(super) async fn render_thread_snapshot(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        snapshot: ThreadEventSnapshot,
        resume_restored_queue: bool,
    ) -> Result<()> {
        let retain_side_view = self.side_retention_enabled(tui);
        let preserve_screen = self.prepare_screen_for_selection(tui, thread_id);
        let mut init = self.chatwidget_init_for_forked_or_resumed_thread(
            tui,
            self.config.clone(),
            /*initial_user_message*/ None,
        );
        if let Some(session) = &snapshot.session
            && session.model_provider_id != self.chat_widget.quota_provider_id()
        {
            let account = app_server
                .read_thread_account(session)
                .await
                .unwrap_or_default();
            self.apply_session_account(&mut init, account);
        }
        self.park_dot();
        let retain_previous = self.prepare_view_for_selection(tui, thread_id);
        let presented = preserve_screen.then(|| std::mem::take(&mut self.conversation_frame));
        let before_replay = if retain_side_view {
            self.view_for_thread_mut(thread_id)
                .map(ThreadView::take_reading_for_replay)
        } else {
            None
        };
        self.install_thread_widget(
            thread_id,
            init,
            snapshot.session.as_ref(),
            self.task_root,
            retain_previous,
        );
        self.before_replay = before_replay;
        if let Some(frame) = presented {
            self.conversation_frame = frame;
        }
        self.prepare_focused_widget(tui, app_server, thread_id);
        if retain_side_view {
            // Even a superseding selection must leave queued history its original cells and view.
            tui.clear_pending_history_lines();
            if !preserve_screen {
                tui.clear_for_thread_switch()?;
            }
        } else {
            self.reset_for_thread_switch(tui)?;
        }
        self.pending_thread_switch_resets += 1;
        self.app_event_tx.send(if preserve_screen {
            AppEvent::ResetTranscriptForThreadSwitchPreservingScreen
        } else {
            AppEvent::ResetTranscriptForThreadSwitch
        });
        self.replay_thread_snapshot(snapshot, resume_restored_queue);
        self.app_event_tx
            .send(AppEvent::RestoreBackgroundTerminals(thread_id));
        archived_thread::show_cached_read_only_thread(self, thread_id);
        if retain_side_view {
            self.chat_widget
                .run_commit_tick_with_scope(CommitTickScope::Replay);
        }
        self.queue_thread_replay_finished(thread_id);
        Ok(())
    }

    pub(super) fn queue_thread_replay_finished(&mut self, thread_id: ThreadId) {
        // Input and page workers must wait for the queued header and rows after the reset.
        self.pending_thread_switch_resets += 1;
        self.app_event_tx
            .send(AppEvent::ThreadReplayFinished(thread_id));
    }

    fn selection_side_parent(&self, id: ThreadId) -> Option<ThreadId> {
        if let Some((parent, agent)) = self.docked_agent()
            && (id == parent || id == agent)
        {
            return Some(parent);
        }
        self.threads
            .side_threads
            .get(&self.side_pair_key(id)?)
            .map(|side| side.parent_thread_id)
    }

    pub(super) fn prepare_screen_for_selection(
        &mut self,
        tui: &tui::Tui,
        thread_id: ThreadId,
    ) -> bool {
        let docked_resume = self.docked_task_opening(tui);
        if self
            .current_displayed_thread_id()
            .is_some_and(|id| id != thread_id)
            && let Some(pane) = self.threads.sidebars.get_mut(&self.sidebar_parent())
        {
            pane.desktop_click = None;
        }
        if let Some((parent, agent)) = self.docked_agent()
            && matches!(self.current_displayed_thread_id(), Some(id) if id != thread_id)
            && (thread_id == parent || thread_id == agent)
        {
            self.sidebar_mut().focus_document_request = None;
        }
        let preserve_screen = self.side_retention_enabled(tui)
            && (docked_resume
                || self.selection_side_parent(thread_id).is_some_and(|parent| {
                    self.current_displayed_thread_id()
                        .and_then(|id| self.selection_side_parent(id))
                        == Some(parent)
                }));
        self.startup_protected_input_boundary |= docked_resume;
        preserve_screen
    }

    fn prepare_focused_widget(
        &mut self,
        tui: &tui::Tui,
        app_server: &AppServerSession,
        thread_id: ThreadId,
    ) {
        self.chat_widget
            .set_task_mentions_enabled(app_server.task_tools_available(thread_id));
        self.chat_widget
            .note_rendered_width(tui.terminal.last_known_screen_size.width);
        archived_thread::show_cached_read_only_thread(self, thread_id);
        if self.agents().is_parent_owned(thread_id) {
            self.chat_widget.set_parent_owned_thread();
        }
    }

    pub(super) fn install_thread_widget(
        &mut self,
        thread_id: ThreadId,
        init: crate::chatwidget::ChatWidgetInit,
        session: Option<&ThreadSessionState>,
        task_root: Option<ThreadKey>,
        retain_previous: bool,
    ) {
        let widget = ChatWidget::new_with_app_event(init);
        if retain_previous {
            let key = self.thread_view_key(thread_id);
            self.insert_attached_widget(key, widget, task_root);
            self.select_widget(WidgetSelection::Install(key), session);
        } else {
            self.replace_chat_widget_for_session(widget, session, Some(thread_id));
        }
    }

    fn prepare_view_for_selection(&mut self, tui: &tui::Tui, destination: ThreadId) -> bool {
        let Some(previous) = self.active_thread_id().filter(|id| *id != destination) else {
            return false;
        };
        if self.can_park_view(previous) {
            return true;
        }
        if self.pending_thread_switch_resets == 0
            && self.side_retention_enabled(tui)
            && self.side_pair_key(previous).is_some()
        {
            // The pane is still visible. Keep its editor for painting while
            // requiring a fresh snapshot before it can accept input again.
            self.thread_views.detach();
            return true;
        }
        false
    }

    pub(super) fn replace_chat_widget(&mut self, chat_widget: ChatWidget) {
        self.replace_chat_widget_for_session(
            chat_widget,
            /*session*/ None,
            self.active_thread_id(),
        );
    }

    pub(super) fn select_loaded_view(&mut self, key: ThreadKey) {
        self.park_dot();
        self.select_widget(WidgetSelection::Select(key), /*session*/ None);
    }

    pub(super) fn replace_chat_widget_for_session(
        &mut self,
        chat_widget: ChatWidget,
        session: Option<&ThreadSessionState>,
        thread_id: Option<ThreadId>,
    ) {
        self.select_widget(
            WidgetSelection::Replace(Box::new(chat_widget), thread_id),
            session,
        );
    }

    /// Transfer the state shared by all editors in this terminal, including
    /// the yank register, key guard, account notices and last-written OSC title.
    fn select_widget(&mut self, next: WidgetSelection, session: Option<&ThreadSessionState>) {
        self.conversation_frame = Default::default();
        self.statusline_picker = None;
        self.pending_right_click_paste = None;
        self.chat_widget.cancel_image_paste();
        self.chat_widget.cancel_composer_primary();
        self.chat_widget
            .rendered_selection
            .borrow_mut()
            .view
            .cancel_primary();
        self.sync_dot_availability();
        self.config_notification_test_pending = None;
        let replacing = !matches!(next, WidgetSelection::Select(_));
        let same_backend = match &next {
            WidgetSelection::Replace(..) => true,
            WidgetSelection::Select(key) | WidgetSelection::Install(key) => {
                self.selected_backend_id() == key.backend_id
            }
        };
        let departing = &mut self.thread_views.current_mut().chat_widget;
        if departing.has_realtime_handoff() && !departing.realtime_conversation_is_running() {
            self.threads.retain_realtime_replay_state(
                departing,
                !matches!(next, WidgetSelection::Replace(..)),
            );
        }
        let mut retired = None;
        let (previous, chat_widget, task_root) = match next {
            WidgetSelection::Replace(widget, thread_id) => {
                self.bind_thread_view(thread_id);
                self.commit_animation = None;
                self.focus_updates.clear();
                let previous = retired.insert(widget);
                let current = self.thread_views.current_mut();
                std::mem::swap(previous.as_mut(), &mut current.chat_widget);
                (
                    previous.as_mut(),
                    &mut current.chat_widget,
                    current.task_root,
                )
            }
            WidgetSelection::Select(key) | WidgetSelection::Install(key) => {
                let Some((previous, current)) = self.thread_views.switch(key) else {
                    unreachable!("both views were validated before selecting the destination");
                };
                (
                    &mut previous.chat_widget,
                    &mut current.chat_widget,
                    current.task_root,
                )
            }
        };
        self.file_search.bind(
            chat_widget.config_ref().cwd.to_path_buf(),
            chat_widget.event_sender(),
        );
        chat_widget.inherit_view_transition_key_guard(previous);
        if replacing {
            // The new widget has no thread ID yet, but its catalog may belong to the old thread.
            chat_widget.daybreak_refresh_pending =
                session.is_some() && previous.thread_id().is_some();
        }
        chat_widget.fork_in_progress = previous.fork_in_progress;
        // Transfer the last-written terminal title to the replacement widget
        // so it knows what OSC title is currently displayed. Without this, the
        // new widget would redundantly clear and rewrite the same title, causing
        // a visible flicker in some terminals.
        let previous_terminal_title = previous.last_terminal_title.take();
        if !replacing || chat_widget.last_terminal_title.is_none() {
            chat_widget.last_terminal_title = previous_terminal_title;
        }
        chat_widget.statusline_feature_enabled = previous.statusline_feature_enabled;
        if same_backend {
            chat_widget.config_panel_tui = previous.config_panel_tui.clone();
            chat_widget.config_panel_tui.mouse_scroll_speed =
                chat_widget.local_settings.tui.mouse_scroll_speed;
            chat_widget.statusline_blocked_by_policy = previous.statusline_blocked_by_policy;
            chat_widget.remote_connection = previous.remote_connection.clone();
            chat_widget.snapshot_local_images = self.app_server_target.uses_remote_workspace();
            chat_widget.thread_params_mode = previous.thread_params_mode;
            chat_widget.app_server_path_convention = previous.app_server_path_convention;
            chat_widget.pending_cloud_turn_settings = previous.pending_cloud_turn_settings.clone();
            chat_widget.set_local_worktree_operations(previous.local_worktree_operations);
            chat_widget.windows_sandbox_local_server = previous.windows_sandbox_local_server;
            if replacing {
                chat_widget.windows_sandbox_host = WindowsSandboxHost::Unknown;
            }
            #[cfg(any(target_os = "windows", test))]
            {
                chat_widget.windows_sandbox_elevated_setup_complete =
                    previous.windows_sandbox_elevated_setup_complete;
            }
        }
        // Different providers can report identical account details.
        let thread_provider = session
            .map(|session| session.model_provider_id.as_str())
            .or_else(|| (!replacing).then(|| chat_widget.quota_provider_id()));
        let provider_changed = !same_backend
            || thread_provider.is_some_and(|provider| {
                provider != previous.quota_provider_id()
                    || chat_widget.config_ref().model_providers.get(provider)
                        != previous.config_ref().model_providers.get(provider)
            });
        // Switching live views preserves their own gateway balances and restarts polling.
        let quota_changed = provider_changed || previous.provider_usage_changed(session);
        let lost_chatgpt_account =
            previous.has_chatgpt_account() && !chat_widget.has_chatgpt_account();
        if quota_changed || lost_chatgpt_account {
            self.rate_limit_hard_stop_generation =
                self.rate_limit_hard_stop_generation.wrapping_add(1);
            self.rate_limit_refresh_state.invalidate_recovery();
        } else if self.rate_limit_refresh_state.has_pending_recovery() {
            chat_widget.hold_rate_limit_recovery();
        }
        if same_backend
            && chat_widget.status_account_display() == previous.status_account_display()
            && chat_widget.has_chatgpt_account() == previous.has_chatgpt_account()
        {
            if !quota_changed {
                chat_widget.inherit_backend_banner_state(previous);
            } else if !provider_changed {
                chat_widget.inherit_provider_spend_warning(previous);
            }
            chat_widget.inherit_security_setup(previous);
        }
        chat_widget
            .picker_usage_mut()
            .inherit(previous.picker_usage_mut());
        if same_backend
            && !replacing
            && task_root.map(|key| key.thread_id) != chat_widget.thread_id()
        {
            chat_widget.collab_agent_metadata = Arc::clone(&previous.collab_agent_metadata);
        } else if same_backend {
            for (thread_id, entry) in self.threads.agents.get(task_root).ordered_threads() {
                chat_widget.set_collab_agent_metadata(
                    thread_id,
                    entry.agent_nickname.clone(),
                    entry.agent_role.clone(),
                );
            }
        }
        chat_widget.restore_kill_buffer_snapshot(previous.take_kill_buffer_snapshot());
        crate::markdown_render::preferences::init(chat_widget.local_settings.tui.rendering);
        if previous.realtime_conversation_is_running() {
            previous.park_voice();
            let key = previous.view_id().parked_key();
            self.background_voice = match retired {
                Some(widget) => Some((*widget).into()),
                None => key
                    .and_then(|key| self.thread_views.remove(key))
                    .map(super::voice_owner::BackgroundVoice),
            };
        }
        if same_backend && self.chat_widget.thread_params_mode == crate::ThreadParamsMode::Cloud {
            self.bind_cloud_account_skills(self.selected_backend_id());
        }
        thread_links::defer_parent_input(&mut self.thread_views);
        self.refresh_agent_picker();
    }
}
