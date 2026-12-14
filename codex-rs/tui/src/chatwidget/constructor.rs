//! Construction and initial wiring for `ChatWidget`.

use super::*;

impl ChatWidget {
    pub(crate) fn view_id(&self) -> &crate::backend_id::ThreadViewId {
        self.app_event_tx.view_id()
    }

    pub(crate) fn event_sender(&self) -> &AppEventSender {
        &self.app_event_tx
    }

    /// Keep painting the live peer after the app mailbox rotates. Its composer
    /// stays on the old sender, so focusing this thread requires a fresh widget.
    pub(crate) fn rebind_parked_view(
        &mut self,
        app: &AppEventSender,
        key: crate::backend_id::ThreadKey,
    ) {
        self.app_event_tx = app.for_widget(Some(key.backend_id));
        self.park_view(key);
    }

    pub(crate) fn park_view(&mut self, key: crate::backend_id::ThreadKey) {
        self.view_id().set_parked_key(Some(key));
        if let Some(welcome) = &mut self.model_welcome {
            welcome.park();
        }
        self.statusline_read = None;
    }

    pub(crate) fn leave_focus(&mut self, key: crate::backend_id::ThreadKey) {
        self.flush_pending_composer_input();
        self.park_view(key);
        self.pending_notification = None;
        self.run_commit_tick_with_scope(CommitTickScope::Replay);
    }

    pub(crate) fn set_dot_typing(&mut self, label: Option<&crate::dot::typing::Label>) {
        use crate::dot::cell::TypingIndicator;

        if self.dot_typing.as_ref().map(|indicator| &indicator.label) == label {
            return;
        }
        self.dot_typing = label.map(|label| TypingIndicator {
            label: label.clone(),
            started_at: self
                .dot_typing
                .as_ref()
                .map_or_else(tokio::time::Instant::now, |i| i.started_at),
            motion: crate::motion::MotionMode::from_animations_enabled(
                self.local_settings.tui.animations && self.local_settings.tui.effects.progress,
            ),
            frames: self.frame_requester.clone(),
        });
        self.request_redraw();
    }
    pub(crate) fn new_for_dot(init: ChatWidgetInit, room: String, name: &str) -> Self {
        let mut widget = Self::new_with_app_event(init);
        widget.dot_room = Some(room);
        widget.sync_image_paste_enabled();
        widget.thread_name = Some(normalize_thread_name(name).unwrap_or_else(|| "Your Dot".into()));
        widget.sync_context_window_visibility();
        widget.refresh_status_surfaces();
        widget.transcript.active_cell = None;
        widget
    }
    pub(crate) fn new_with_app_event(common: ChatWidgetInit) -> Self {
        let mut widget = Self::new_with_op_target(common, CodexOpTarget::AppEvent);
        widget.bottom_pane.enable_agents_navigation();
        widget
    }

    pub(super) fn new_with_op_target(
        common: ChatWidgetInit,
        codex_op_target: CodexOpTarget,
    ) -> Self {
        let ChatWidgetInit {
            config,
            local_settings,
            frame_requester,
            app_event_tx,
            workspace_command_runner,
            initial_user_message,
            enhanced_keys_supported,
            has_chatgpt_account,
            requires_openai_auth,
            has_codex_backend_auth,
            model_catalog,
            feedback,
            is_first_run,
            status_account_display,
            initial_plan_type,
            model,
            startup_tooltip_override,
            status_line_invalid_items_warned,
            terminal_title_invalid_items_warned,
            session_telemetry,
        } = common;
        // Keep asynchronous widget callbacks scoped separately from the app and other widgets.
        let app_event_tx = app_event_tx.for_widget(model_catalog.backend);
        let model = model.filter(|m| !m.trim().is_empty());
        let mut config = config;
        config.model = model.clone();
        let prevent_idle_sleep = config.features.enabled(Feature::PreventIdleSleep);
        let placeholder = PLACEHOLDER.to_string();
        let side_placeholder = SIDE_PLACEHOLDER.to_string();

        let model_override = model.as_deref();
        let model_for_header = model
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL_DISPLAY_NAME.to_string());
        let active_collaboration_mask =
            Self::initial_collaboration_mask(&config, model_catalog.as_ref(), model_override);
        let header_model = active_collaboration_mask
            .as_ref()
            .and_then(|mask| mask.model.clone())
            .unwrap_or_else(|| model_for_header.clone());
        let fallback_default = Settings {
            model: header_model.clone(),
            reasoning_effort: None,
            developer_instructions: None,
        };
        // Collaboration modes start in Default mode.
        let current_collaboration_mode = CollaborationMode {
            mode: ModeKind::Default,
            settings: fallback_default,
        };

        let empty_state_animation = crate::empty_state_animation::EmptyStateAnimation::default();
        let header = Self::placeholder_session_header_cell(&config);
        let active_cell = Some(header);

        let current_cwd = PathUri::from_abs_path(&config.cwd);
        let current_workspace_roots = config
            .workspace_roots
            .iter()
            .map(PathUri::from_abs_path)
            .collect();
        let effective_service_tier = crate::service_tier_resolution::effective_service_tier(
            config.service_tier.as_deref(),
            local_settings.notices.fast_default_opt_out,
            config.features.get(),
            &header_model,
            &model_catalog.try_list_models().unwrap_or_default(),
        );
        let runtime_keymap = RuntimeKeymap::for_session(
            &local_settings.tui.keymap,
            local_settings.workspace_enabled(&config),
        )
        .ok();
        let default_keymap = RuntimeKeymap::defaults();
        let copy_last_response_binding = runtime_keymap
            .as_ref()
            .map(|keymap| keymap.app.copy.clone())
            .unwrap_or_else(|| default_keymap.app.copy.clone());
        let chat_keymap = runtime_keymap
            .as_ref()
            .map(|keymap| keymap.chat.clone())
            .unwrap_or_else(|| default_keymap.chat.clone());
        let pet_http_client = codex_http_client::RouteAwareClientPool::new(
            config.http_client_factory(),
            codex_http_client::ClientRouteClass::Other,
        );
        let config_panel_tui = local_settings.tui.clone();
        let mut widget = Self {
            model_welcome: (!is_first_run).then(crate::app::ModelWelcome::default),
            empty_state_animation: std::cell::RefCell::new(empty_state_animation),
            daybreak_enabled: false,
            app_event_tx: app_event_tx.clone(),
            frame_requester: frame_requester.clone(),
            codex_op_target,
            bottom_pane: BottomPane::new(BottomPaneParams {
                frame_requester,
                app_event_tx,
                has_input_focus: true,
                enhanced_keys_supported,
                placeholder_text: placeholder.clone(),
                disable_paste_burst: local_settings.tui.disable_paste_burst.unwrap_or(false),
                animations_enabled: local_settings.tui.animations,
                effects: local_settings.tui.effects,
                skills: None,
            }),
            bidi_layout: false,
            transcript: TranscriptState::new(active_cell),
            raw_output_mode: local_settings.tui.raw_output_mode,
            needs_config_rebuild: false,
            config,
            local_settings,
            config_panel_tui,
            config_panel_reasoning_summary: None,
            effective_service_tier,
            skills_all: Vec::new(),
            skills_initial_state: None,
            current_collaboration_mode,
            active_collaboration_mask,
            effort_before_persistent: HashMap::new(),
            has_chatgpt_account,
            requires_openai_auth,
            has_codex_backend_auth,
            model_catalog,
            model_popup_request_id: None,
            daybreak_refresh_pending: false,
            cloud_picker_selection: None,
            pending_cloud_turn_settings: None,
            permission_popup_pending: false,
            permission_popup_request_id: None,
            permission_discovery: None,
            inline_permission_profile_selection: None,
            worktree_popup_request_id: None,
            permission_profiles_menu_opened: false,
            model_popup_model_ids: Vec::new(),
            session_telemetry,
            session_header: SessionHeader::new(header_model),
            initial_user_message,
            status_account_display,
            remote_connection: None,
            app_server_path_convention: None,
            statusline_feature_enabled: false,
            statusline_blocked_by_policy: false,
            statusline_read: None,
            statusline_disconnected: false,
            snapshot_local_images: false,
            thread_params_mode: crate::app_server_session::ThreadParamsMode::Embedded,
            pending_image_submission: None,
            local_worktree_operations: true,
            windows_sandbox_local_server: false,
            windows_sandbox_config: Default::default(),
            windows_sandbox_host: crate::app::WindowsSandboxHost::Unknown,
            #[cfg(any(target_os = "windows", test))]
            windows_sandbox_elevated_setup_complete: false,
            token_info: None,
            token_usage_pending: false,
            rate_limit_snapshots_by_limit_id: BTreeMap::new(),
            provider_usage_unavailable_for: None,
            inherited_quota_provider: None,
            active_status: std::sync::Weak::new(),
            pending_status_quota: HashMap::new(),
            pending_rate_limit_reset_request_id: None,
            pending_rate_limit_reset_idempotency_key: None,
            rate_limit_reset_picker_request_id: None,
            pending_rate_limit_reset_hint_request_id: None,
            pending_usage_menu_rate_limit_request_id: None,
            pending_rate_limit_reset_hint: None,
            available_rate_limit_reset_credits: None,
            next_rate_limit_reset_request_id: 0,
            account_plan: initial_plan_type,
            quota_plan: None,
            plan_type: initial_plan_type,
            codex_rate_limit_reached_type: None,
            codex_spend_control_reached: None,
            rate_limit_warnings: RateLimitWarningState::default(),
            clock_format: crate::clock_format::ClockFormat::system(),
            usage_notice_state: usage_notice::UsageNoticeState::default(),
            backend_banner_state: backend_banners::BackendBannerState::default(),
            security_setup_request_id: uuid::Uuid::new_v4(),
            security_setup_presented: false,
            security_setup_identity: None,
            security_setup_dismissed: false,
            year_recap: None,
            automatic_model_switch_state: backend_banners::AutomaticModelSwitchState::default(),
            backend_banner_notice_model: None,
            luna_reserve_notice_account_id: None,
            warning_display_state: WarningDisplayState::default(),
            composer_images: None,
            rendered_selection: Default::default(),
            rate_limit_switch_prompt: RateLimitSwitchPromptState::default(),
            add_credits_nudge_email_in_flight: None,
            adaptive_chunking: AdaptiveChunkingPolicy::default(),
            stream_controller: None,
            plan_stream_controller: None,
            pending_stream_consolidations: 0,
            pending_clipboard: None,
            pending_image_paste: None,
            suppress_image_paste_until: Instant::now(),
            copy_last_response_binding,
            running_commands: HashMap::new(),
            collab_agent_metadata: Arc::default(),
            pending_collab_spawn_requests: HashMap::new(),
            suppressed_exec_calls: HashSet::new(),
            last_unified_wait: None,
            unified_exec_wait_streak: None,
            turn_lifecycle: TurnLifecycleState::new(prevent_idle_sleep),
            safety_recourse: None,
            pending_safety_rewrite: None,
            realtime_conversation: RealtimeConversationUiState::default(),
            realtime_conversation_available_for_thread: false,
            safety_buffering: SafetyBufferingState::default(),
            task_complete_pending: false,
            unified_exec_processes: Vec::new(),
            pending_terminal_restore: None,
            mcp_startup_status: None,
            mcp_startup_last_diagnostics: HashMap::new(),
            connectors: ConnectorsState::default(),
            ide_context: IdeContextState::default(),
            plugins_cache: PluginsCacheState::default(),
            plugin_account_generation: ConnectorScopeGeneration::default(),
            pending_plugin_mentions_refresh: None,
            pending_cloud_skills_refresh: None,
            plugins_fetch_state: PluginListFetchState::default(),
            plugin_remote_sections_loading: false,
            plugin_remote_sections_loaded: false,
            plugin_remote_section_errors: Vec::new(),
            plugin_install_apps_needing_auth: Vec::new(),
            plugin_install_auth_flow: None,
            plugins_active_tab_id: None,
            newly_installed_marketplace_tab_id: None,
            interrupts: InterruptManager::new(),
            reasoning_buffer: String::new(),
            reasoning_header: None,
            reasoning_summary_parts: Vec::new(),
            status_state: StatusState::default(),
            review: ReviewState::default(),
            active_hook_cell: None,
            pet_http_client,
            ambient_pet: None,
            configured_pet_load_generation: None,
            pet_picker_preview_state: crate::pets::PetPickerPreviewState::default(),
            pet_picker_preview_pet: None,
            pet_picker_preview_request_id: None,
            pet_picker_preview_image_visible: std::cell::Cell::new(/*value*/ false),
            pet_selection_load_request_id: None,
            #[cfg(test)]
            pet_image_support_override: None,
            thread_id: None,
            pending_cloud_thread: None,
            cloud_task_login: Default::default(),
            thread_name: None,
            thread_rename_block_message: None,
            active_side_conversation: false,
            opening_dot: None,
            dot_room: None,
            dot_typing: None,
            dot_retry_draft: None,
            dot_reply: None,
            blocks_direct_input: false,
            read_only_thread: None,
            read_only_history: false,
            thread_settings_confirmed: false,
            confirmed_permissions: None,
            provider_error: None,
            fork_in_progress: false,
            misalignment_policy_violation: None,
            normal_placeholder_text: placeholder,
            side_placeholder_text: side_placeholder,
            forked_from: None,
            interrupted_turn_notice_mode: InterruptedTurnNoticeMode::Default,
            input_queue: InputQueueState::default(),
            thread_stream_disconnected: false,
            pending_cloud_status: None,
            intercepted_cloud_completion: None,
            safety_buffering_prompt: None,
            safety_buffering_source: UserMessageSource::Prompt,
            chat_keymap,
            permission_shortcut_pending: false,
            show_welcome_banner: is_first_run,
            startup_tooltip_override,
            suppress_session_configured_redraw: false,
            suppress_initial_user_message_submit: false,
            pending_notification: None,
            quit_shortcut_expires_at: None,
            has_alternate_backend: false,
            new_backend_label: None,
            cloud_environment_name: None,
            quick_dial_menu: false,
            quick_dial_menu_key_guard: None,
            quit_shortcut_key: None,
            turn_runtime_metrics: RuntimeMetricsSummary::default(),
            last_rendered_width: std::cell::Cell::new(None),
            feedback,
            current_rollout_path: None,
            current_cwd,
            current_workspace_roots,
            default_environment_cwd: None,
            workspace_command_runner,
            instruction_source_paths: Vec::new(),
            session_network_proxy: None,
            status_line_invalid_items_warned,
            terminal_title_invalid_items_warned,
            last_terminal_title: None,
            last_terminal_title_requires_action: false,
            terminal_title_setup_original_items: None,
            status_surface_overrides: StatusSurfaceOverrides::default(),
            terminal_title_animation_origin: Instant::now(),
            terminal_title_next_refresh: None,
            status_line_project_root_name_cache: None,
            status_line_branch: None,
            status_line_branch_cwd: None,
            status_line_branch_pending: false,
            status_line_branch_lookup_complete: false,
            status_line_git_summary: None,
            status_line_git_summary_context: None,
            status_line_git_summary_pending: None,
            status_line_git_summary_lookup_complete: false,
            status_line_workspace_headline: None,
            status_line_workspace_headline_pending_request_id: None,
            status_line_workspace_headline_last_requested_at: None,
            status_line_workspace_messages_disabled: false,
            thread_usage: thread_usage::ThreadUsageState::default(),
            current_goal_status_indicator: None,
            current_goal_status: None,
            external_editor_state: ExternalEditorState::Closed,
            last_rendered_user_message_display: None,
            last_rendered_user_message_client_id: None,
            last_non_retry_error: None,
            #[cfg(test)]
            test_codex_home: None,
        };

        widget.bottom_pane.set_picker_usage_home(
            widget.local_settings.codex_home.as_path(),
            widget.local_settings.history.persistence,
        );
        if let Some(keymap) = runtime_keymap {
            widget.bottom_pane.set_keymap_bindings(&keymap);
        }
        if widget.local_settings.tui.vim_mode_default {
            widget.bottom_pane.enable_vim_in_insert_mode();
        } else {
            widget.bottom_pane.set_vim_enabled(/*enabled*/ false);
        }
        widget
            .bottom_pane
            .set_status_line_enabled(!widget.configured_status_line_items().is_empty());
        widget
            .bottom_pane
            .set_collaboration_modes_enabled(/*enabled*/ true);
        widget.sync_model_commands();
        widget.sync_worktrees_enabled();
        widget.sync_plugins_command_enabled();
        widget.sync_goal_command_enabled();
        widget.sync_pets_enabled();
        widget
            .bottom_pane
            .set_dot_command_enabled(widget.config.features.enabled(Feature::TuiDots));
        widget
            .bottom_pane
            .set_voice_command_enabled(/*enabled*/ false);
        widget.sync_mentions_v2_enabled();
        widget.update_collaboration_mode_indicator();

        widget
            .bottom_pane
            .set_connectors_enabled(widget.connectors_enabled());
        widget
            .bottom_pane
            .set_token_activity_command_enabled(widget.has_codex_backend_auth);
        widget.refresh_status_surfaces();

        widget
    }
}
