//! Shared App fixtures for app submodule unit tests.
//!
//! This module keeps heavyweight `App` construction and config-inspection helpers available to
//! focused sibling test modules without making `app/tests.rs` the only practical place to test
//! app-owned behavior.
//! Return the large fixture on the heap so async scenarios do not embed it in their stack frames.

pub(crate) use super::dots::connect_with_stable_fixture_login;
use super::owned_transcript::tests::buffer_text;
use super::*;
use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
use crate::test_support::boxed_future;
use codex_models_manager::test_support::construct_model_info_offline_for_tests;
use codex_models_manager::test_support::get_model_offline_for_tests;

pub(crate) use super::cloud_switch_wait::ClipboardHandoff;
pub(crate) use super::cloud_switch_wait::wait_for_cloud_switch;

impl App {
    pub(super) fn handle_consolidate_agent_message(
        &mut self,
        tui: &mut tui::Tui,
        source: history_cell::AgentMarkdownCell,
        emitted_cells: usize,
        scrollback_reflow: crate::app_event::ConsolidationScrollbackReflow,
        deferred_history_cell: Option<Box<dyn HistoryCell>>,
    ) -> Result<()> {
        let reflow = self.update_history(tui, |view, output| {
            view.consolidate_agent_message(
                output,
                source,
                emitted_cells,
                scrollback_reflow,
                deferred_history_cell,
            )
        });
        self.finish_stream_reflow(tui, reflow)
    }

    pub(super) fn prepend_older_transcript_cells(&mut self, cells: Vec<Arc<dyn HistoryCell>>) {
        self.thread_views
            .current_mut()
            .prepend_older_transcript_cells(cells, self.overlay.as_mut());
    }

    pub(super) fn join_older_activity_group(&mut self, boundary: usize, turns: &[Turn]) {
        self.thread_views.current_mut().join_older_activity_group(
            boundary,
            turns,
            self.overlay.as_mut(),
        );
    }
}

impl super::thread_views::ThreadView {
    pub(super) fn render_transcript(&mut self, area: Rect, buf: &mut ratatui::buffer::Buffer) {
        self.transcript_view
            .render(area, buf, &self.transcript_cells);
    }

    pub(super) fn selected_transcript_text(&mut self) -> Option<String> {
        self.transcript_view.selected_text(&self.transcript_cells)
    }
}

impl App {
    fn set_test_displayed_thread(&mut self, thread_id: ThreadId) {
        if self.active_thread_id().is_none() {
            self.bind_thread_view(Some(thread_id));
            self.thread_views.detach();
        }
    }

    pub(super) fn visible_sidebar_tab(&self) -> Option<crate::sidebar_tab_strip::SidebarTab> {
        self.sidebar()?.visible_content()?.tab()
    }

    pub(super) async fn open_preview(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        name: &str,
    ) -> Result<crate::sidebar_tab_strip::SidebarTab> {
        let source = self
            .current_displayed_thread_id()
            .expect("displayed thread");
        let original = codex_app_server_client::AppServerPath::from_app_server(name);
        let cwd = codex_utils_path_uri::PathUri::from_abs_path(&self.config.cwd);
        let path = crate::app_server_session::fs::resolve_preview_path(&original, &cwd)?;
        let target = crate::markdown_render::FileLink {
            path: name.into(),
            location: None,
            environment: None,
        }
        .target();
        let path = path.into();
        boxed_future!(self.open_resolved_document(
            tui, server, source, original, path, target, /*focus*/ true,
        ))
        .await?;
        Ok(self.visible_sidebar_tab().expect("focused document"))
    }

    pub(super) fn configure_test_thread(&mut self, thread_id: ThreadId) {
        let session = super::tests::test_thread_session(thread_id, self.config.cwd.to_path_buf());
        self.configure_test_session(session);
    }

    pub(super) fn configure_test_session(&mut self, session: ThreadSessionState) {
        self.set_test_displayed_thread(session.thread_id);
        self.chat_widget.handle_thread_session(session);
    }

    pub(super) fn configure_test_thread_quiet(&mut self, thread_id: ThreadId) {
        let session = super::tests::test_thread_session(thread_id, self.config.cwd.to_path_buf());
        self.configure_test_session_quiet(session);
    }

    pub(super) fn configure_test_session_quiet(&mut self, session: ThreadSessionState) {
        self.set_test_displayed_thread(session.thread_id);
        self.chat_widget.handle_thread_session_quiet(session);
    }
}

/// Opt in to testing the original Command Center modal through the chat widget.
pub(super) fn use_modal_agents_overview(app: &mut App) {
    app.config
        .features
        .disable(Feature::TuiWorkspace)
        .expect("disable TUI workspace for the modal fixture");
    app.cli_kv_overrides
        .push(("features.tui_workspace".to_owned(), false.into()));
}

pub(super) fn enable_side_retention(app: &mut App) -> Result<()> {
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    app.keymap = crate::keymap::RuntimeKeymap::for_session(
        &app.local_settings.tui.keymap,
        app.local_settings.workspace_enabled(&app.config),
    )
    .map_err(color_eyre::eyre::Report::msg)?;
    Ok(())
}

pub(super) fn side_frame(app: &mut App, tui: &mut tui::Tui, size: Size) -> Result<String> {
    let size = tui.screen_size_for_event(&TuiEvent::Resize(size))?;
    app.handle_draw_pre_render(tui, size)?;
    app.render_chat_widget_frame(tui, size)?;
    Ok(buffer_text(tui.terminal.previous_buffer()))
}

pub(crate) async fn make_test_app() -> Box<App> {
    let (mut chat_widget, app_event_tx, _rx, _op_rx) =
        boxed_future!(make_chatwidget_manual_with_sender()).await;
    let test_codex_home = chat_widget.test_codex_home.take();
    let config = chat_widget.config_ref().clone();
    let file_search = FileSearchManager::new(config.cwd.to_path_buf(), app_event_tx.clone());
    let model = get_model_offline_for_tests(config.model.as_deref());
    let session_telemetry = test_session_telemetry(&config, model.as_str());

    Box::new(App {
        statusline_picker: None,
        statusline_metrics: Default::default(),
        provider_writes: HashMap::new(),
        feature_write_lock: Arc::default(),
        voice_settings_pending: false,
        config_notification_test_generation: 0,
        config_notification_test_pending: None,
        model_catalog: chat_widget.model_catalog(),
        session_telemetry,
        terminal_size_tags: Default::default(),
        backend_event_generations: HashMap::new(),
        backend_registry: Default::default(),
        local_settings: chat_widget.local_settings.clone(),
        app_event_tx,
        model_offers: Default::default(),
        thread_views: ThreadViews::new(Default::default(), chat_widget),
        workspace_command_runner: None,
        backend_preference_context: backend_selection::BackendPreferenceContext::new(
            &config,
            Some(config.cwd.to_path_buf()),
        ),
        launch_cwd: config.cwd.to_path_buf(),
        runtime_working_directory_override: None,
        config,
        realtime_call_client: Arc::default(),
        cli_kv_overrides: Vec::new(),
        harness_overrides: ConfigOverrides::default(),
        loader_overrides: LoaderOverrides::without_managed_config_for_tests(),
        cloud_config_bundle: CloudConfigBundleLoader::default(),
        runtime_approval_policy_override: None,
        runtime_approvals_reviewer_override: None,
        runtime_permission_profile_override: None,
        file_search,
        conversation_frame: Default::default(),
        overlay: None,
        retained_analytics: None,
        pending_thread_switch_resets: 0,
        pending_input_drain: None,
        enhanced_keys_supported: false,
        keymap: crate::keymap::RuntimeKeymap::defaults(),
        key_chord_matcher: crate::keymap::KeyChordMatcher::default(),
        routed_key_activation: None,
        status_line_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        terminal_title_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        tui_log_dir: Default::default(),
        feedback: codex_feedback::CodexFeedback::new(),
        feedback_audience: FeedbackAudience::External,
        environment_manager: Arc::new(EnvironmentManager::default_for_tests()),
        app_server_target: crate::AppServerTarget::Embedded,
        pending_right_click_paste: None,
        right_click_paste_environment: super::right_click_paste::PasteEnvironment {
            platform_default: true,
            ssh: false,
            wsl: false,
            owner: crate::terminal_capabilities::PasteOwner::Application,
        },
        reconnect: Default::default(),
        daemon_cli_executable: None,
        pending_update_action: None,
        daemon_restart: None,
        remote_control_pending: false,
        pending_shutdown_exit_thread_id: None,
        windows_sandbox: WindowsSandboxState::default(),
        threads: Default::default(),
        background_voice: None,
        cloud_title_shutdown: Default::default(),
        navigation: Default::default(),
        agents_overview: Default::default(),
        saved_openings: Default::default(),
        model_preview_load: None,
        zoomed_thread: None,
        exact_sidebar_width: None,
        divider_drag: None,
        pane_resize: None,
        passive_link_drag: None,
        sidebar_press: None,
        dynamic_tool_status_updates: tokio::sync::broadcast::channel(/*capacity*/ 64).0,
        pending_startup_thread_start: false,
        pending_server_version_notice: None,
        pending_open_resume_picker: false,
        pending_working_directory_change: None,
        pending_start_managed_worktree: None,
        pending_managed_worktree_creation: false,
        pending_managed_worktree_created: None,
        pending_managed_worktree_transition: None,
        pending_managed_worktree_attach: None,
        startup_protected_input_boundary: false,
        startup_pending_protected_request: false,
        account_email_request_id: None,
        rate_limit_hard_stop_generation: 0,
        rate_limit_refresh_state: Default::default(),
        pending_mcp_login_start: None,
        active_mcp_login_ids: HashMap::new(),
        pending_toggles: Default::default(),
        _test_codex_home: test_codex_home,
    })
}

fn test_session_telemetry(config: &Config, model: &str) -> SessionTelemetry {
    let model_info =
        construct_model_info_offline_for_tests(model, &config.to_models_manager_config());
    SessionTelemetry::new(
        ThreadId::new(),
        model,
        model_info.slug.as_str(),
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test_originator".to_string(),
        /*log_user_prompts*/ false,
        "test".to_string(),
        serde_json::from_value(serde_json::json!("cli"))
            .expect("cli session source should deserialize"),
    )
}

pub(super) fn app_enabled_in_effective_config(config: &Config, app_id: &str) -> Option<bool> {
    config
        .config_layer_stack
        .effective_config()
        .as_table()
        .and_then(|table| table.get("apps"))
        .and_then(TomlValue::as_table)
        .and_then(|apps| apps.get(app_id))
        .and_then(TomlValue::as_table)
        .and_then(|app| app.get("enabled"))
        .and_then(TomlValue::as_bool)
}
