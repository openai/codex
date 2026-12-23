//! Session configuration and thread-header orchestration for `ChatWidget`.
//! Confirmed model-picker changes can offer the flourish only on their original task; the app
//! checks the previous model when it applies the final selection.

use super::*;
use crate::history_cell::ForkedThreadHistoryCell;
use crate::style::accent_color;

impl ChatWidget {
    /// Voice transcripts, renames and goals can save a thread without a live turn.
    pub(crate) fn has_persistable_activity(&self) -> bool {
        self.is_agent_turn_running()
            || self.last_turn_id().is_some()
            || self.may_receive_realtime_transcripts()
            || self.thread_name.is_some()
            || self.current_goal_status.is_some()
    }

    /// A parked widget continues the session it originally received. Read-only
    /// snapshots need reattachment, and voice uses its own background owner.
    pub(crate) fn has_retainable_thread(&self, thread_id: ThreadId) -> bool {
        self.thread_id == Some(thread_id)
            && self.bottom_pane.thread_view_id() == self.view_id()
            && !self.has_undispatched_input()
            && self.thread_settings_confirmed
            && !self.read_only_history
            && !self.is_read_only_view()
            && !self.has_provider_error()
            && !self.thread_stream_disconnected
            && !self.has_realtime_handoff()
    }

    /// Reconcile this task with retained account state before sending its initial or queued prompt.
    pub(crate) fn schedule_backend_banner_fallback(&mut self, thread_id: ThreadId) -> bool {
        if self.rate_limit_source() != Some(RateLimitSource::Account)
            || (self.current_model() != crate::model_catalog::LUNA_RESERVE_MODEL
                && self.backend_banner_fallback().is_none())
        {
            return false;
        }
        self.hold_rate_limit_recovery();
        self.app_event_tx
            .send(AppEvent::ApplyBackendBannerFallback { thread_id });
        true
    }

    pub(crate) fn accept_startup_approval_policy(
        &mut self,
        app_policy: &mut Constrained<codex_protocol::protocol::AskForApproval>,
        server_policy: AskForApproval,
    ) -> codex_config::ConstraintResult<()> {
        let server_policy = server_policy.to_core();
        if app_policy.can_set(&server_policy).is_err() {
            let local = app_policy.clone();
            *app_policy = Constrained::new(server_policy, move |candidate| {
                if *candidate == server_policy {
                    Ok(())
                } else {
                    local.can_set(candidate)
                }
            })?;
            self.config.permissions.approval_policy = app_policy.clone();
        }
        Ok(())
    }

    /// Show first-run guidance and the composer flourish only on an empty, fresh task.
    pub(crate) fn mark_fresh_task(
        &mut self,
        started: &crate::app_server_session::AppServerStartedThread,
    ) {
        if started.turns.is_empty()
            && started.session.forked_from_id.is_none()
            && !started.blocks_direct_input
            && self.initial_user_message.is_none()
            && !self.is_user_turn_pending_or_running()
        {
            if self.show_welcome_banner && self.local_settings.tui.show_tooltips {
                self.transcript.getting_started = Some(history_cell::getting_started());
                self.bump_active_cell_revision();
            }
            self.bottom_pane
                .mark_fresh_task_for_sparkle(&started.session.model, &self.local_settings.tui);
        } else {
            self.bottom_pane.dismiss_composer_sparkle();
        }
    }

    pub(crate) fn set_sparkle_terminal_focus(&mut self, focused: bool) {
        self.bottom_pane.set_sparkle_terminal_focus(focused);
    }

    pub(crate) fn prepare_composer_sparkle_key(&self, key: KeyEvent) {
        self.bottom_pane.prepare_composer_sparkle_key(key);
    }

    pub(crate) fn sparkle_thread_for_picker_action(&self, model: &str) -> Option<ThreadId> {
        self.thread_id()
            .filter(|_| BottomPane::is_sparkle_model(model))
    }

    pub(crate) fn on_sparkle_model_selected_from_picker(&mut self, model: &str) {
        if self.current_model() == model {
            self.bottom_pane
                .select_sparkle_model(model, &self.local_settings.tui);
        }
    }

    pub(crate) fn custom_statusline_enabled(&self) -> bool {
        // Provider reads use the displayed thread's MCP connection, which native Cloud lacks.
        self.statusline_feature_enabled
            && !self.statusline_blocked_by_policy
            && self.thread_params_mode != crate::ThreadParamsMode::Cloud
    }

    fn on_session_configured_with_display_and_fork_parent_title(
        &mut self,
        session: ThreadSessionState,
        display: SessionConfiguredDisplay,
        fork_parent_title: Option<String>,
    ) {
        let pending = self.pending_cloud_thread;
        if pending.is_some_and(|id| id != session.thread_id) {
            return;
        }
        self.instruction_source_paths = session.instruction_source_paths.clone();
        self.windows_sandbox_host =
            if !self.windows_sandbox_local_server && self.remote_connection.is_some() {
                crate::app::WindowsSandboxHost::Remote
            } else {
                session.windows_sandbox_host
            };
        self.invalidate_permission_discovery();
        self.permission_discovery = None;
        self.permission_profiles_menu_opened = false;
        self.transcript.reset_copy_history();
        let history_metadata = session.message_history.unwrap_or_default();
        self.bottom_pane.set_history_metadata(
            session.thread_id,
            history_metadata.log_id,
            history_metadata.entry_count,
        );
        self.set_skills(/*skills*/ None);
        self.session_network_proxy = session.network_proxy.clone();
        let previous_thread_id = self.thread_id;
        // Initial thread setup can dismiss an account refresh before its model list arrives.
        let initial_refresh_pending =
            previous_thread_id.is_none() && self.model_popup_request_id.is_some();
        let needs_catalog_check = self.daybreak_refresh_pending;
        if self.provider_usage_changed(Some(&session)) {
            self.rate_limit_snapshots_by_limit_id.clear();
            self.provider_usage_unavailable_for = None;
            self.usage_notice_state.spend_notice = None;
        }
        if previous_thread_id != Some(session.thread_id) {
            self.effort_before_persistent.clear();
        }
        // Before the first thread, /model cannot open. Keep a populated catalog's
        // matching refresh. Later switches dismiss the old picker and restart the request.
        let scoped_refresh_pending = self.model_popup_request_id.is_some()
            && self.has_chatgpt_account()
            && self.thread_params_mode != crate::ThreadParamsMode::Cloud
            && self.model_catalog.provider() == Some(session.model_provider_id.as_str());
        let keep_startup_catalog_refresh = initial_refresh_pending
            && scoped_refresh_pending
            && !self.model_catalog.models().is_empty();
        if self.cloud_picker_selection.is_some()
            || (previous_thread_id != Some(session.thread_id) && !keep_startup_catalog_refresh)
        {
            self.dismiss_stale_model_picker();
        }
        let cwd_changed = self.current_cwd != session.cwd;
        let connector_scope_changed = previous_thread_id != Some(session.thread_id) || cwd_changed;
        self.thread_id = Some(session.thread_id);
        self.read_only_history = session.read_only_history;
        self.thread_settings_confirmed = session.thread_settings_confirmed;
        self.confirmed_permissions = session.confirmed_permissions.clone();
        self.sync_context_window_visibility();
        self.daybreak_enabled = self.config.features.enabled(Feature::CliDaybreak)
            && session.daybreak_enabled
            && !matches!(display, SessionConfiguredDisplay::SideConversation);
        #[cfg(target_os = "windows")]
        if self.windows_sandbox_local_server
            && matches!(self.codex_op_target, CodexOpTarget::AppEvent)
        {
            self.windows_sandbox_config = Default::default();
            self.set_windows_sandbox_mode(/*mode*/ None);
            self.app_event_tx.send(AppEvent::RefreshWindowsSandbox {
                thread_id: session.thread_id,
            });
        }
        self.realtime_conversation_available_for_thread =
            codex_realtime_webrtc::RealtimeWebrtcSession::is_supported();
        self.bottom_pane
            .set_voice_command_enabled(self.realtime_conversation_available_for_thread);
        self.bottom_pane
            .set_queue_submissions(/*queue_submissions*/ false);
        // A server-only provider may already match the catalog even though bootstrap used
        // the client's default (for example, when the server returned an unscoped list).
        let provider_changed = self.config.model_provider_id != session.model_provider_id;
        self.set_model_provider(&session.model_provider_id);
        if previous_thread_id != self.thread_id {
            if previous_thread_id.is_some() {
                self.dismiss_getting_started();
            }
            let refresh_provider = (previous_thread_id.is_some()
                || cwd_changed
                || provider_changed
                || needs_catalog_check)
                && self.daybreak_uses_api_key_auth();
            let load_missing_models = self.model_catalog.models().is_empty()
                && (initial_refresh_pending
                    || self.thread_params_mode == crate::ThreadParamsMode::Cloud);
            if self.model_popup_request_id.is_none()
                && (refresh_provider || load_missing_models || scoped_refresh_pending)
            {
                self.refresh_account_scoped_models();
            }
            self.backend_banner_notice_model = None;
            self.automatic_model_switch_state =
                backend_banners::AutomaticModelSwitchState::default();
            self.review.recent_auto_review_denials = RecentAutoReviewDenials::default();
            self.dismiss_status_view();
            self.clear_thread_usage_state();
        }
        let has_turn_history =
            previous_thread_id == self.thread_id && self.turn_lifecycle.has_turn_history;
        self.turn_lifecycle.reset_thread();
        self.turn_lifecycle.has_turn_history = has_turn_history;
        self.safety_recourse = None;
        self.clear_safety_buffering();
        self.thread_name = session.thread_name.clone();
        self.current_goal_status_indicator = None;
        self.current_goal_status = None;
        self.update_collaboration_mode_indicator();
        self.forked_from = session.forked_from_id;
        self.current_rollout_path = session.rollout_path.clone();
        self.default_environment_cwd
            .clone_from(&session.default_environment_cwd);
        self.current_cwd = session.cwd.clone();
        if let Ok(native_cwd) = session.cwd.to_abs_path() {
            self.config.cwd = native_cwd;
        }
        if previous_thread_id.is_none()
            && let Some(event) = crate::app::provider::refresh_list_if_present(self)
        {
            self.app_event_tx.send(AppEvent::Provider(event));
        }
        self.set_daybreak_enabled(self.daybreak_enabled);
        if connector_scope_changed {
            self.invalidate_connector_scope();
        }
        self.current_workspace_roots
            .clone_from(&session.runtime_workspace_roots);
        crate::session_state::sync_local_workspace_roots(
            &mut self.config,
            &self.current_workspace_roots,
        );
        self.config.service_tier = session.service_tier.clone();
        self.effective_service_tier = session.service_tier.clone();
        if let Err(err) = self
            .config
            .permissions
            .approval_policy
            .set(session.approval_policy.to_core())
        {
            tracing::warn!(%err, "failed to sync approval_policy from SessionConfigured");
            self.config.permissions.approval_policy =
                Constrained::allow_only(session.approval_policy.to_core());
        }
        let permission_snapshot = PermissionProfileSnapshot::from_session_snapshot(
            crate::session_state::display_profile_for_roots(
                session.permission_profile.clone(),
                &session.runtime_workspace_roots,
            ),
            session.active_permission_profile.clone(),
        );
        let permission_sync = self
            .config
            .permissions
            .set_permission_profile_from_session_snapshot(permission_snapshot.clone());
        if let Err(err) = permission_sync {
            tracing::warn!(%err, "failed to sync permissions from SessionConfigured");
            if let Err(replace_err) = self
                .config
                .permissions
                .replace_permission_profile_from_session_snapshot(permission_snapshot)
            {
                tracing::error!(
                    %replace_err,
                    "failed to replace permissions from SessionConfigured after constraint fallback"
                );
            }
        }
        self.config.approvals_reviewer = session.approvals_reviewer;
        self.status_line_project_root_name_cache = None;
        let forked_from_id = session.forked_from_id;
        let default_model = session.model.clone();
        self.current_collaboration_mode = self.current_collaboration_mode.with_updates(
            Some(default_model.clone()),
            Some(session.reasoning_effort.clone()),
            /*developer_instructions*/ None,
        );
        if session.reasoning_effort == Some(ReasoningEffortConfig::Ultra) {
            self.set_plan_mode_reasoning_effort(Some(ReasoningEffortConfig::Ultra));
        }
        match session.collaboration_mode.as_deref() {
            Some(collaboration_mode) => {
                self.set_effective_collaboration_mode(collaboration_mode.clone());
            }
            None if pending.is_some() && self.active_mode_kind() == ModeKind::Plan => {
                if let Some(mask) = &mut self.active_collaboration_mask {
                    mask.model = Some(default_model);
                    mask.reasoning_effort = Some(session.reasoning_effort.clone());
                }
            }
            None => {
                self.active_collaboration_mask = Self::initial_collaboration_mask(
                    &self.config,
                    self.model_catalog.as_ref(),
                    Some(&default_model),
                );
                if let Some(mask) = self.active_collaboration_mask.as_mut() {
                    mask.reasoning_effort = Some(session.reasoning_effort.clone());
                }
                self.update_collaboration_mode_indicator();
            }
        }
        let effort = self.effective_reasoning_effort();
        self.bottom_pane
            .set_active_reasoning_effort_baseline(effort.as_ref());
        self.refresh_model_display();
        self.refresh_status_surfaces();
        if previous_thread_id != self.thread_id {
            self.schedule_backend_banner_fallback(session.thread_id);
        }
        self.sync_model_commands();
        self.sync_worktrees_enabled();
        self.sync_plugins_command_enabled();
        self.sync_goal_command_enabled();
        self.refresh_plugin_mentions();
        let model_for_header = self.current_model().to_string();
        if display == SessionConfiguredDisplay::Normal {
            let startup_tooltip_override = self.startup_tooltip_override.take();
            let session_info_cell = history_cell::new_session_info(
                &self.config,
                &self.local_settings,
                &model_for_header,
                self.model_catalog.display_name(&session.model),
                &session,
                self.show_welcome_banner,
                startup_tooltip_override,
                self.plan_type,
            );
            self.apply_session_info_cell(session_info_cell);
        } else if self
            .transcript
            .active_cell
            .as_ref()
            .is_some_and(|cell| cell.as_any().is::<history_cell::SessionHeaderHistoryCell>())
        {
            self.transcript.active_cell = None;
            self.bump_active_cell_revision();
        }
        // Emit notices after replacing or removing the placeholder header.
        if previous_thread_id != self.thread_id
            && !matches!(display, SessionConfiguredDisplay::SideConversation)
        {
            if self.daybreak_enabled_for_model(self.current_model()) {
                let notice = history_cell::new_info_event(
                    "Daybreak is on for new turns.".into(),
                    /*hint*/ None,
                );
                self.add_to_history(history_cell::SessionNoticeCell(notice));
            } else {
                self.notify_daybreak_change(/*was_paused*/ false);
            }
        }
        self.transcript.committed_turn_response = None;
        // Local skill discovery depends on the cwd. Cloud replay can reuse the account catalog.
        self.refresh_skills_for_current_cwd(
            self.thread_params_mode != crate::ThreadParamsMode::Cloud,
        );
        self.refresh_connector_mentions(/*force_refresh*/ false);
        let initial_user_message_pending = self.initial_user_message.is_some();
        self.submit_initial_user_message_if_pending();
        if self.mcp_startup_status.is_none()
            && (!initial_user_message_pending || self.is_user_turn_pending_or_running())
        {
            self.maybe_send_next_queued_input();
        }
        if display == SessionConfiguredDisplay::Normal
            && let Some(forked_from_id) = forked_from_id
        {
            self.emit_forked_thread_event(forked_from_id, fork_parent_title);
        }
        if !self.suppress_session_configured_redraw {
            self.request_redraw();
        }
    }

    pub(crate) fn handle_thread_session(&mut self, session: ThreadSessionState) {
        let fork_parent_title = session.fork_parent_title.clone();
        self.on_session_configured_with_display_and_fork_parent_title(
            session,
            SessionConfiguredDisplay::Normal,
            fork_parent_title,
        );
    }

    pub(crate) fn handle_thread_session_quiet(&mut self, session: ThreadSessionState) {
        self.on_session_configured_with_display_and_fork_parent_title(
            session,
            SessionConfiguredDisplay::Quiet,
            /*fork_parent_title*/ None,
        );
    }

    pub(crate) fn handle_side_thread_session(&mut self, session: ThreadSessionState) {
        let fork_parent_title = session.fork_parent_title.clone();
        self.on_session_configured_with_display_and_fork_parent_title(
            session,
            SessionConfiguredDisplay::SideConversation,
            fork_parent_title,
        );
    }

    pub(super) fn emit_forked_thread_event(
        &mut self,
        forked_from_id: ThreadId,
        fork_parent_title: Option<String>,
    ) {
        let forked_from_id_text = forked_from_id.to_string();
        let line: Line<'static> = if let Some(name) = fork_parent_title
            && !name.trim().is_empty()
        {
            vec![
                "• ".dim(),
                "Thread forked from ".into(),
                name.fg(accent_color()),
                " (".into(),
                forked_from_id_text.fg(accent_color()),
                ")".into(),
            ]
            .into()
        } else {
            vec![
                "• ".dim(),
                "Thread forked from ".into(),
                forked_from_id_text.fg(accent_color()),
            ]
            .into()
        };
        self.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
            ForkedThreadHistoryCell(PlainHistoryCell::new(vec![line])),
        )));
    }

    /// Clear history-derived state while preserving this thread's settings and goal.
    pub(crate) fn reset_after_prompt_revert(
        &mut self,
        rollout_path: Option<PathBuf>,
        retained_turns: &[Turn],
    ) {
        self.current_rollout_path = rollout_path;
        self.clear_background_terminals();
        self.input_queue.clear();
        self.reset_realtime_conversation();
        // Finish any output not yet drained from the old runtime without live completion actions.
        self.on_task_complete(
            /*last_agent_message*/ None, /*completion*/ None, /*from_replay*/ true,
        );
        self.turn_lifecycle.reset_thread();
        self.turn_lifecycle.has_turn_history = !retained_turns.is_empty();
        self.review = Default::default();
        self.transcript.take_active_cell();
        self.transcript.pending_command_rows.clear();
        self.transcript.reset_copy_history();
        self.transcript.reset_turn_flags();
        for turn in retained_turns {
            let mut replaying_delegation = false;
            for item in turn.item_payloads() {
                if matches!(item, ThreadItemPayload::UserMessage { content, .. }
                    if realtime::realtime_delegation_input(content).is_some())
                {
                    replaying_delegation = true;
                }
                if replaying_delegation && realtime::is_private_realtime_agent_item(item) {
                    continue;
                }
                let (markdown, source) = match item {
                    ThreadItemPayload::AgentMessage { text, .. } => (
                        parse_assistant_markdown(text, self.config.cwd.as_path()).visible_markdown,
                        text,
                    ),
                    ThreadItemPayload::Plan { text, .. } => (text.clone(), text),
                    _ => continue,
                };
                if !markdown.trim().is_empty() {
                    self.transcript
                        .record_agent_markdown(markdown, source.clone());
                }
            }
        }
        self.transcript.last_plan_progress = None;
        self.last_rendered_user_message_display = None;
        self.last_rendered_user_message_client_id = None;
        self.clear_pending_rate_limit_reset_hint();
        self.set_token_info(/*info*/ None);
        self.bottom_pane.clear_pending_questions();
        self.bottom_pane.set_task_running(/*running*/ false);
        self.refresh_status_surfaces();
    }

    pub(crate) fn emit_prompt_edit_thread_event(&mut self) {
        let line: Line<'static> = vec![
            "• ".dim(),
            "Conversation reverted to this point. File changes are unchanged.".into(),
        ]
        .into();
        self.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
            PlainHistoryCell::new(vec![line]),
        )));
    }

    /// Show a provisional or manually chosen name before its server notification arrives.
    pub(crate) fn display_thread_name(&mut self, id: ThreadId, name: impl Into<Option<String>>) {
        if self.thread_id() == Some(id) {
            self.thread_name = name.into();
            self.refresh_status_surfaces();
            self.request_redraw();
        }
    }

    /// Update name metadata silently, including late and replayed notifications.
    pub(crate) fn on_thread_name_updated(
        &mut self,
        thread_id: ThreadId,
        thread_name: Option<String>,
    ) {
        if self.thread_id == Some(thread_id) {
            self.thread_name = thread_name;
            self.refresh_status_surfaces();
            self.request_redraw();
            self.maybe_send_next_queued_input();
        }
    }

    pub(super) fn set_skills(&mut self, skills: Option<Vec<SkillMetadata>>) {
        self.bottom_pane.set_skills(skills);
    }
}
