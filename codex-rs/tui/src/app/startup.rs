//! Startup bootstrap, draft handoff, and protected-input orchestration for the TUI app.
//!
//! Owns the main app run loop from app-server bootstrap through terminal shutdown. Startup input
//! remains isolated from protected interactive requests until the initialized composer owns it.
//! Queued resume history replaces the provisional loading frame only when it is ready to render.
//! Explicit local launch permissions remain runtime overrides across new sessions only.
//!
//! Start background work in a synchronous handler with `Task::spawn(async move { ... })`
//! and add `Some(value) = task(&mut slot) => { … }` to `wait::select!`.

mod wait;

use super::backend_selection::NewBackendSession;
use super::reconnect::ReconnectState;
use super::startup_bootstrap::bootstrap_server_owned_start;
use super::startup_bootstrap::uses_server_owned_fresh_bootstrap;
use super::*;
use crate::app_event::AgentsOverviewAction;
use crate::app_server_session::confirm_added_directories;
use crate::reactive::Task;
use crate::session_start::SessionStartAction;
use crate::session_start::SessionStartConfig;
use crate::session_start::SessionStartOutcome;
use crate::session_start::cancel_session_start;
use crate::session_start::complete_session_start;
use crate::unarchive_prompt::run_unarchive_prompt;
use codex_protocol::config_types::SandboxMode;
use color_eyre::eyre::ContextCompat;

fn spawn_startup_thread_start(
    app_server: &AppServerSession,
    local_settings: crate::local_settings::LocalSettings,
    config: Config,
    mut launch_choices: crate::app_server_session::StartupLaunchChoices,
    app_event_tx: AppEventSender,
    worktree: Option<crate::ManagedTuiWorktree>,
    preference_context: backend_selection::BackendPreferenceContext,
) {
    let backend_id = app_server.backend_id();
    let request_handle = app_server.request_handle();
    let thread_params_mode = app_server.thread_params_mode();
    let remote_cwd_override = app_server.remote_cwd_override().map(Path::to_path_buf);
    let thread_tool_transport = app_server.thread_tool_transport();
    tokio::spawn(async move {
        let cloud_environment = if thread_params_mode == crate::ThreadParamsMode::Cloud {
            preference_context
                .cloud_environment(&local_settings, &request_handle)
                .await
        } else {
            None
        };
        if let Some(env) = &cloud_environment {
            launch_choices.cloud_environment = Some(
                codex_app_server_client::EnvironmentSelection::Saved(env.id.clone()),
            );
        }
        let result = crate::app_server_session::start_thread_with_request_handle(
            request_handle,
            &local_settings,
            config,
            thread_params_mode,
            remote_cwd_override,
            thread_tool_transport,
            launch_choices,
        )
        .await
        .and_then(|started| {
            if let Some(worktree) = worktree.as_ref() {
                worktree.bind(started.session.thread_id)?;
            }
            Ok(started)
        });
        app_event_tx.send(AppEvent::StartupThreadStarted {
            backend_id,
            result,
            cloud_environment,
        });
    });
}

pub(super) fn startup_config_cwd<'a>(
    config: &'a Config,
    app_server: &'a AppServerSession,
    app_server_target: &AppServerTarget,
    resumed_cwd: Option<&'a Path>,
) -> &'a Path {
    match app_server_target {
        AppServerTarget::Embedded | AppServerTarget::LocalDaemon { .. } => config.cwd.as_path(),
        AppServerTarget::Remote { .. } => app_server
            .remote_cwd_override()
            .or(resumed_cwd)
            .unwrap_or(Path::new(".")),
        AppServerTarget::Cloud => app_server.remote_cwd_override().unwrap_or(Path::new(".")),
    }
}

/// Resolve once for the initial server. A missing config response (Cloud or a failed
/// optional resume/fork read) keeps the built-in footer.
pub(super) fn statusline_enabled(
    bootstrap: &AppServerBootstrap,
    startup_config: Option<&crate::config_update::EffectiveConfig>,
    cli_kv_overrides: &[(String, TomlValue)],
) -> bool {
    let Some(response) = startup_config else {
        return false;
    };
    if let Some(required) = bootstrap.required_statusline_enabled {
        return required;
    }
    let feature = Feature::TuiExtensionsStatusLine;
    match response
        .config
        .additional
        .get("features")
        .and_then(|features| features.get(feature.key()))
    {
        Some(value) => value.as_bool() == Some(true),
        // A remote server or an older daemon can omit the key even when the
        // user explicitly passed --disable for this invocation.
        None => codex_config::build_cli_overrides_layer(cli_kv_overrides)
            .get("features")
            .and_then(|features| features.get(feature.key()))
            .and_then(TomlValue::as_bool)
            .unwrap_or_else(|| feature.default_enabled()),
    }
}

pub(super) fn prepare_fresh_startup_config(
    config: &mut Config,
    app_server: &AppServerSession,
    defaults: &crate::config_update::EffectiveConfig,
    cli_kv_overrides: &[(String, TomlValue)],
    harness_overrides: &ConfigOverrides,
    environments: &EnvironmentManager,
) -> crate::projectless::AppliedDefaults {
    super::new_session::overlay_startup_defaults(
        config,
        &defaults.config,
        cli_kv_overrides,
        harness_overrides,
    );
    let projectless = crate::projectless::apply_defaults(
        config,
        harness_overrides,
        app_server,
        environments,
        defaults,
    );
    apply_managed_new_thread_defaults(
        config,
        app_server.managed_new_thread_defaults(),
        cli_kv_overrides,
        harness_overrides,
    );
    projectless
}

pub(super) fn startup_model(
    config: &Config,
    bootstrap: &AppServerBootstrap,
    server_defaults_read: bool,
) -> Result<String> {
    config
        .model
        .clone()
        .or_else(|| {
            if server_defaults_read {
                // Legacy bootstrap paths may be seeded with local config, which can differ from a
                // cleared server model. Use the server catalog when config/read returned model: null.
                bootstrap
                    .available_models
                    .iter()
                    .find(|model| model.is_default)
                    .or_else(|| bootstrap.available_models.first())
                    .map(|model| model.model.clone())
                    .or_else(|| bootstrap.default_model.clone())
            } else {
                bootstrap.default_model.clone()
            }
        })
        .wrap_err("The initial app-server connection did not provide a startup model.")
}

impl App {
    pub(super) fn retain_explicit_permission_overrides(&mut self) {
        self.runtime_approval_policy_override = self
            .runtime_approval_policy_override
            .filter(|policy| matches!(policy, RuntimeApprovalPolicyOverride::Explicit(_)));
        self.runtime_permission_profile_override = self
            .runtime_permission_profile_override
            .take()
            .filter(|profile| {
                profile.turn_override == RuntimePermissionProfileTurnOverride::LegacySandbox
            });
    }

    pub(super) fn prepare_fresh_permission_overrides(&mut self, preset: Option<&Config>) {
        self.retain_explicit_permission_overrides();
        // Compare explicit launch restrictions across directories without replaying them on turns.
        if self.app_server_target.uses_remote_workspace()
            || self.runtime_permission_profile_override.is_some()
        {
            return;
        }
        let source = preset.unwrap_or(&self.config);
        let layers = &source.config_layer_stack;
        let guard = match source.permissions.active_permission_profile() {
            Some(active) => {
                // A rule supplied at launch may apply through an inherited profile.
                let explicit = crate::resume_permissions::ResumePermissions::from_overrides(
                    source,
                    &self.harness_overrides,
                );
                !active.id.starts_with(':')
                    && (explicit.profile
                        || crate::app_server_session::launch_value(layers, "default_permissions")
                            .and_then(toml::Value::as_str)
                            == Some(active.id.as_str())
                        || crate::app_server_session::launch_value(layers, "permissions")
                            .is_some_and(|rules| rules.get(&active.id).is_some()))
            }
            None => {
                let mode = self.harness_overrides.sandbox_mode.or_else(|| {
                    let flags = &self.cli_kv_overrides;
                    let (_, mode) = flags.iter().rfind(|(key, _)| key == "sandbox_mode")?;
                    mode.clone().try_into().ok()
                });
                mode == Some(SandboxMode::WorkspaceWrite)
                    || crate::app_server_session::launch_value(layers, "sandbox_workspace_write")
                        .is_some()
            }
        };
        if guard {
            self.runtime_permission_profile_override = Some(RuntimePermissionProfileOverride {
                turn_override: RuntimePermissionProfileTurnOverride::DirectoryGuard,
                ..RuntimePermissionProfileOverride::from_config(source)
            });
        }
    }

    /// Retain the existing explicit overrides for resume and managed worktree forks.
    pub(super) fn remember_launch_permissions(&mut self) {
        if self.app_server_target.thread_params_mode()
            == crate::app_server_session::ThreadParamsMode::Remote
        {
            return;
        }
        let selected = crate::resume_permissions::ResumePermissions::from_overrides(
            &self.config,
            &self.harness_overrides,
        );
        if selected.approval_policy {
            self.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Explicit(
                self.config.permissions.approval_policy.value().into(),
            ));
        }
        if selected.approvals_reviewer {
            self.runtime_approvals_reviewer_override = Some(self.config.approvals_reviewer);
        }
        if selected.profile {
            let profile = RuntimePermissionProfileOverride::from_config(&self.config);
            // The server owns constrained profiles that legacy turn parameters cannot express.
            self.runtime_permission_profile_override =
                (profile.active_permission_profile.is_some()
                    || crate::app_server_session::turn_permissions_overrides(
                        TurnPermissionsOverride::LegacySandbox(
                            self.config.permissions.effective_permission_profile(),
                        ),
                        self.config.cwd.as_path(),
                    )
                    .is_ok())
                .then_some(profile);
        }
    }

    pub(super) fn awaiting_side_replay(&self, tui: &tui::Tui) -> bool {
        self.pending_thread_switch_resets != 0
            && (self.side_retention_enabled(tui) || self.scrollback_side_chats_enabled())
    }

    /// A standalone Cloud session can change environments even without another host.
    fn cloud_navigation_active(&self) -> bool {
        self.config.features.enabled(Feature::TuiMultiBackend)
            && (self.app_server_target == AppServerTarget::Cloud
                || self.backend_registry.connected_cloud_owner().is_some())
    }

    /// Apply queued app events before input can cross a backend or side-chat switch.
    pub(super) fn can_read_terminal_after_thread_switch(
        &self,
        tui: &tui::Tui,
        app_event_rx: &mpsc::UnboundedReceiver<AppEvent>,
    ) -> bool {
        let archives = &self.threads.overview.pending_archives;
        self.focus_updates.is_empty()
            && self.pending_input_drain.is_none()
            && self.pending_thread_switch_resets == 0
            && archives.values().all(|job| job.resume.is_none())
            && (app_event_rx.is_empty()
                || (!self.chat_widget.has_pending_submission()
                    // Apply the previous toggle before the next key reads the checkbox.
                    && !self.chat_widget.plugin_list_is_active()
                    // Apply earlier effort changes before a trial can switch models.
                    && self.presented_trial().is_none()
                    && !self.backtrack.revert_queued
                    && !self.cloud_navigation_active()
                    && !self.side_retention_enabled(tui)
                    && self
                        .current_displayed_thread_id()
                        .and_then(|id| self.side_pair_key(id))
                        .is_none()))
    }

    /// A different editor's modal must be painted and drained even if the old editor had one.
    pub(super) fn protect_new_view_input(
        &mut self,
        previous: &mut crate::backend_id::ThreadViewId,
        tui: &mut tui::Tui,
        events: &mpsc::UnboundedReceiver<AppEvent>,
    ) -> Result<()> {
        if previous == self.chat_widget.view_id() {
            return Ok(());
        }
        self.startup_protected_input_boundary = true;
        if self.chat_widget.has_active_modal() {
            self.render_startup_frame(tui, events)?;
            if self.pending_input_drain.is_some() || self.awaiting_side_replay(tui) {
                return Ok(());
            }
        }
        *previous = self.chat_widget.view_id().clone();
        Ok(())
    }

    /// Keep the provisional loading frame until queued history reaches the owned transcript.
    /// Visible startup decisions and the agent overview must still render immediately.
    pub(super) fn render_startup_frame(
        &mut self,
        tui: &mut tui::Tui,
        app_event_rx: &mpsc::UnboundedReceiver<AppEvent>,
    ) -> Result<()> {
        if self.pending_input_drain.is_some()
            || self.awaiting_side_replay(tui)
            || (tui.is_owned_screen()
                && !app_event_rx.is_empty()
                && !self.chat_widget.has_active_view())
        {
            return Ok(());
        }
        self.chat_widget.pre_draw_tick();
        let screen_size = tui.prepare_draw_size()?;
        self.handle_draw_pre_render(tui, screen_size)?;
        self.render_chat_widget_frame(tui, screen_size)?;
        if self.chat_widget.has_active_modal() && self.startup_protected_input_boundary {
            self.discard_startup_modal_input(tui)?;
        }
        Ok(())
    }

    /// Keep a visible modal closed to input if the terminal has not settled yet. The next input
    /// event retries the drain instead of acting on the modal; server events can continue meanwhile.
    pub(super) fn discard_startup_modal_input(&mut self, tui: &mut tui::Tui) -> Result<()> {
        let drained = tui.discard_pending_input_before_interactive_screen();
        // A press-only terminal can report the held key again after the input drain.
        self.chat_widget
            .protect_modal_from_held_activation_key(Instant::now());
        match drained {
            Ok(()) => self.startup_pending_protected_request = false,
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                self.startup_pending_protected_request = true;
                tracing::warn!(%err, "keeping startup modal input quarantined");
            }
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    /// Recognizes queued requests before they become visible protected screens.
    pub(super) fn has_queued_startup_protected_request(&self) -> bool {
        self.startup_protected_input_boundary
            && (self.active_thread_channel().is_some_and(|channel| {
                // A bounded drain can leave ordinary notifications queued. Only protect
                // input for pending requests, or when their state cannot be inspected.
                !channel.pending_events.is_empty()
                    && channel.store.try_lock().map_or(/*default*/ true, |store| {
                        store.side_parent_pending_status().is_some()
                    })
            }) || self
                .startup_events
                .iter()
                .any(|event| matches!(event, ThreadBufferedEvent::Request(_))))
    }

    /// Only an attached chat can keep the hint. Cloud previews get replaced by history.
    pub(super) fn ready_for_migration_hint(&self) -> bool {
        self.current_displayed_thread_id().is_some()
            && self.pending_thread_switch_resets == 0
            && !self.chat_widget.cloud_connection_pending()
    }

    fn probe_startup_colors(&mut self, tui: &mut tui::Tui) {
        tui.probe_default_colors_after_protected_startup();
        // Windows learns the background only after startup may have cached Mocha.
        #[cfg(windows)]
        self.apply_startup_palette();
    }

    #[cfg(any(windows, test))]
    pub(super) fn apply_startup_palette(&mut self) {
        if self.local_settings.tui.theme.is_none()
            && crate::terminal_palette::default_bg().is_some()
        {
            self.restore_runtime_theme_from_config();
            self.refresh_status_line();
        }
    }

    /// Wait until visible and queued startup decisions cannot consume a delayed OSC response.
    pub(super) fn ready_for_terminal_color_probe(&self, has_pending_app_events: bool) -> bool {
        !has_pending_app_events
            && !self.chat_widget.has_active_view()
            && !self.startup_pending_protected_request
            && !self.has_queued_startup_protected_request()
            && !self.chat_widget.has_pending_protected_request()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        tui: &mut tui::Tui,
        initial_backends: super::backend_sessions::InitialBackendSessions,
        mut config: Config,
        local_settings: crate::local_settings::LocalSettings,
        statusline_metrics: crate::statusline_metrics::StatuslineMetrics,
        log_user_prompt: bool,
        launch_cwd: PathBuf,
        backend_preference_context: backend_selection::BackendPreferenceContext,
        cli_kv_overrides: Vec<(String, TomlValue)>,
        harness_overrides: ConfigOverrides,
        loader_overrides: LoaderOverrides,
        cloud_config_bundle: CloudConfigBundleLoader,
        initial_prompt: Option<String>,
        initial_images: Vec<PathBuf>,
        session_selection: SessionSelection,
        initial_permission_config: Option<Box<Config>>,
        feedback: codex_feedback::CodexFeedback,
        tui_log_dir: PathBuf,
        is_first_run: bool,
        should_prompt_windows_sandbox_nux_at_startup: bool,
        app_server_target: AppServerTarget,
        environment_manager: Arc<EnvironmentManager>,
        startup_elapsed_before_app: Duration,
        startup_bootstrap: Option<AppServerBootstrap>,
        startup_hooks_browser: Option<HooksListEntry>,
        daemon_startup_warning: Option<String>,
        managed_daemon: bool,
        daemon_update_task: &mut Option<JoinHandle<anyhow::Result<()>>>,
        mut startup_draft: StartupDraftPump,
        managed_worktree: Option<crate::ManagedTuiWorktree>,
        daemon_cli_executable: Option<AbsolutePathBuf>,
    ) -> Result<AppExitInfo> {
        async fn shutdown_startup_sessions(sessions: impl IntoIterator<Item = AppServerSession>) {
            let shutdowns = sessions.into_iter().map(AppServerSession::shutdown);
            let shutdown_result: std::io::Result<Vec<()>> = futures::future::join_all(shutdowns)
                .await
                .into_iter()
                .collect();
            if let Err(shutdown_error) = shutdown_result {
                tracing::warn!("app-server shutdown failed: {shutdown_error}");
            }
        }

        async fn shutdown_on_startup_error(
            app_server: AppServerSession,
            other_backends: &mut Vec<AppServerSession>,
            error: impl Into<color_eyre::eyre::Report>,
        ) -> Result<AppExitInfo> {
            shutdown_startup_sessions(std::iter::once(app_server).chain(other_backends.drain(..)))
                .await;
            Err(error.into())
        }

        async fn cancel_startup_sessions(
            app_server: AppServerSession,
            other_backends: &mut Vec<AppServerSession>,
        ) -> AppExitInfo {
            let exit_info = cancel_session_start(app_server).await;
            shutdown_startup_sessions(other_backends.drain(..)).await;
            exit_info
        }

        let super::backend_sessions::InitialBackendSessions {
            initial: mut app_server,
            others: mut other_backends,
            mut discover_cloud,
            check_cloud_login,
        } = initial_backends;
        // Preserve singleton error propagation while releasing all sessions on multi-backend exits.
        macro_rules! startup_try {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) if other_backends.is_empty() => return Err(error.into()),
                    Err(error) => {
                        return shutdown_on_startup_error(app_server, &mut other_backends, error)
                            .await;
                    }
                }
            };
        }
        // Adopt actual launch ownership before constructing session-local preferences.
        startup_try!(tui.prepare_owned_screen(local_settings.tui.fullscreen_transcript));
        let mut local_settings = local_settings.for_tui(tui);
        let mut gateway_notices_enabled = config.config_layer_stack.requirements().gateway_enrolled;
        let startup_started_at = Instant::now();
        if let SessionSelection::Resume(target) | SessionSelection::Fork(target) =
            &session_selection
        {
            startup_try!(target.ensure_backend(app_server.backend_id()));
        }
        let (app_event_tx, mut app_event_rx) = unbounded_channel();
        let saved_openings = super::sidebar_loading::Openings::default();
        let app_event_tx = AppEventSender::for_app(app_event_tx)
            .with_ambiguous_width(tui.terminal.ambiguous_width);
        #[cfg(target_os = "linux")]
        {
            tui.suspend_context.sleep = app_event_tx.system_sleep.linux.clone();
        }
        let _system_sleep_monitor = crate::system_sleep::start(app_event_tx.system_sleep.clone());
        if let Some(message) = project_config_warning(&config) {
            app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
                history_cell::StartupWarningsCell::new(vec![message]),
            )));
        }
        emit_system_bwrap_warning(&app_event_tx, &config);
        tui.set_notification_settings(
            local_settings.tui.notification_settings.method,
            local_settings.tui.notification_settings.condition,
        );

        let harness_overrides = startup_try!(normalize_harness_overrides_for_cwd(
            harness_overrides,
            &config.cwd
        ));
        app_server.model_provider_override = harness_overrides.model_provider.clone();
        let fresh_start = matches!(
            &session_selection,
            SessionSelection::StartFresh | SessionSelection::Exit
        );
        let server_owned_fresh_bootstrap =
            uses_server_owned_fresh_bootstrap(&session_selection, &loader_overrides);
        let mut bootstrap = startup_bootstrap;
        if bootstrap.is_none() && !server_owned_fresh_bootstrap {
            bootstrap = Some(
                match startup_draft
                    .run_until(tui, app_server.bootstrap(&config))
                    .await
                {
                    Ok(bootstrap) => startup_try!(bootstrap),
                    Err(err) => {
                        return shutdown_on_startup_error(app_server, &mut other_backends, err)
                            .await;
                    }
                },
            );
        }
        let resumed_cwd = match &session_selection {
            SessionSelection::Resume(target) => target.cwd.as_deref(),
            _ => None,
        };
        let cwd = startup_config_cwd(&config, &app_server, &app_server_target, resumed_cwd)
            .display()
            .to_string();
        let startup_config = match startup_draft
            .run_until(tui, async {
                let request_handle = app_server.request_handle();
                if app_server_target == AppServerTarget::Cloud {
                    // Cloud returns settings on thread/start and has no config/read RPC.
                    return Ok(None);
                }
                let read_config = crate::config_update::read_effective_config_with_optional_layers(
                    &request_handle,
                    cwd,
                    /*include_layers*/ fresh_start,
                );
                if fresh_start {
                    read_config.await.map(Some)
                } else {
                    tokio::time::timeout(Duration::from_secs(/*secs*/ 2), read_config)
                        .await?
                        .map(Some)
                }
            })
            .await
        {
            Ok(Ok(config)) => config,
            Ok(Err(_)) if !fresh_start => None,
            Ok(Err(err)) => {
                return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
            }
            Err(err) => {
                return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
            }
        };
        let startup_defaults = match startup_config.as_ref() {
            Some(defaults) if fresh_start => prepare_fresh_startup_config(
                &mut config,
                &app_server,
                defaults,
                &cli_kv_overrides,
                &harness_overrides,
                &environment_manager,
            ),
            _ => crate::projectless::AppliedDefaults::default(),
        };
        let mut launch_choices = crate::app_server_session::StartupLaunchChoices::from_launch(
            &cli_kv_overrides,
            &harness_overrides,
            &loader_overrides,
            &config.config_layer_stack,
        );
        if app_server_target == AppServerTarget::Cloud
            && fresh_start
            && backend_preference_context.cli_cloud_environment.is_none()
        {
            let project = crate::app_server_session::CloudThreadStart::Project(
                backend_preference_context.local_cwd.as_deref(),
            );
            launch_choices.cloud_environment =
                match startup_draft.run_until(tui, project.resolve()).await {
                    Ok(environment) => environment,
                    Err(err) => {
                        return shutdown_on_startup_error(app_server, &mut other_backends, err)
                            .await;
                    }
                };
        }
        if matches!(&session_selection, SessionSelection::Fork(_)) {
            // Leave settings without a winning launch choice to the fork destination.
            if launch_choices.model.is_none() {
                config.model = None;
            }
            if launch_choices.effort.is_none() {
                config.model_reasoning_effort = None;
            }
        }
        let bootstrap = match bootstrap {
            Some(bootstrap) => bootstrap,
            None => match startup_draft
                .run_until(
                    tui,
                    bootstrap_server_owned_start(
                        &mut app_server,
                        &mut config,
                        &mut launch_choices,
                        &cli_kv_overrides,
                        &harness_overrides,
                    ),
                )
                .await
            {
                Ok(bootstrap) => startup_try!(bootstrap),
                Err(err) => {
                    return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
                }
            },
        };
        let statusline_feature_enabled =
            statusline_enabled(&bootstrap, startup_config.as_ref(), &cli_kv_overrides);
        if let Some(defaults) = startup_config.as_ref() {
            super::new_session::overlay_reasoning_summary(
                &mut config,
                &defaults.config,
                &cli_kv_overrides,
            );
        }
        if fresh_start {
            launch_choices.apply_model_defaults(app_server.managed_new_thread_defaults());
            launch_choices.apply_tier_defaults(
                app_server.managed_new_thread_defaults(),
                startup_config.as_ref().map(|d| &d.config),
            );
        }
        let has_preset = initial_permission_config.is_some();
        launch_choices.select_startup_permissions(
            initial_permission_config.as_deref(),
            &startup_defaults,
            Some(&bootstrap),
        );
        tracing::debug!(
            has_platform_family = app_server.app_server_platform_family().is_some(),
            has_platform_os = app_server.app_server_platform_os().is_some(),
            "connected app-server platform"
        );
        let bootstrap_ms = bootstrap.duration.as_millis();
        if !server_owned_fresh_bootstrap
            && matches!(&session_selection, SessionSelection::AgentsOverview)
        {
            apply_managed_new_thread_defaults(
                &mut config,
                app_server.managed_new_thread_defaults(),
                &cli_kv_overrides,
                &harness_overrides,
            );
        }
        let defaults = startup_config.as_ref();
        let retry_model = (launch_choices.model.clone(), launch_choices.effort.clone());
        if fresh_start
            && defaults.is_some_and(ModelWelcome::can_promote)
            && !app_server.model_upgrades_blocked
            && app_server.thread_params_mode() == crate::ThreadParamsMode::Embedded
            && loader_overrides.user_config_profile.is_none()
            && bootstrap.has_chatgpt_account
            && bootstrap.catalog_provider.as_deref() == Some(config.model_provider_id.as_str())
        {
            super::model_welcome::launch::new_thread(
                &mut config,
                &mut launch_choices,
                &local_settings,
                &bootstrap.available_models,
                bootstrap.plan_type,
            );
        }
        let cloud = app_server_target == AppServerTarget::Cloud;
        let mut model = if cloud {
            launch_choices
                .model
                .clone()
                .or_else(|| bootstrap.default_model.clone())
        } else {
            Some(startup_try!(startup_model(
                &config,
                &bootstrap,
                fresh_start
            )))
        };
        let available_models = bootstrap.available_models;
        let mut remote_connection =
            crate::status::remote_connection::remote_connection_status_value(
                &app_server_target,
                app_server.server_version(),
            );
        if let Some(connection) = &mut remote_connection {
            connection.is_managed_daemon = connection.is_local_daemon && managed_daemon;
        }
        let mut check_daemon_update =
            matches!(app_server_target, AppServerTarget::LocalDaemon { .. })
                && local_settings.check_for_update_on_startup
                && config.features.enabled(Feature::DaemonUpdates)
                && app_server.server_version().is_some_and(|server| {
                    crate::update_versions::server_version_notice_kind(CODEX_CLI_VERSION, server)
                        == Some(crate::update_versions::ServerVersionNoticeKind::Older)
                });
        let initial_server_version_notice =
            if !matches!(app_server_target, AppServerTarget::Embedded) {
                crate::status::remote_connection::pending_server_version_notice(
                    &local_settings.tui,
                    &app_server_target,
                    config.features.enabled(Feature::DaemonUpdates),
                    app_server.server_codex_home(),
                    CODEX_CLI_VERSION,
                    app_server.server_version(),
                    /*last_shown*/ None,
                )
            } else {
                None
            };
        if let Err(err) = startup_draft.flush_pending_events(tui).await {
            return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
        }
        let exit_info = if cloud
            || (matches!(&session_selection, SessionSelection::Fork(_)) && config.model.is_none())
        {
            None
        } else {
            let result = handle_model_migration_prompt_if_needed(
                tui,
                &mut config,
                &local_settings,
                &mut launch_choices,
                model.as_deref().unwrap_or_default(),
                &app_event_tx,
                &available_models,
            )
            .await;
            startup_try!(result)
        };
        if let Some(exit_info) = exit_info {
            shutdown_startup_sessions(std::iter::once(app_server).chain(other_backends)).await;
            return Ok(exit_info);
        }
        let launch_provider = app_server.explicit_model_provider(&config).or_else(|| {
            startup_config.as_ref().map(|defaults| {
                defaults
                    .config
                    .model_provider
                    .clone()
                    .unwrap_or_else(|| codex_model_provider_info::OPENAI_PROVIDER_ID.to_owned())
            })
        });
        let launch_provider = launch_provider.unwrap_or_else(|| config.model_provider_id.clone());
        if fresh_start && let Some(defaults) = defaults {
            super::new_session::resolve_new_chat_model(
                &app_server,
                &launch_provider,
                &mut config,
                &mut launch_choices,
                defaults,
            );
        }
        if !cloud && config.model.is_some() {
            model = config.model.clone();
        }
        launch_choices.persistent_available = !cloud
            && bootstrap.catalog_provider.as_deref() == Some(launch_provider.as_str())
            && crate::model_catalog::migrate_goals_for_new_chat(
                &available_models,
                model.as_deref(),
            );
        let dynamic_tool_status_updates = tokio::sync::broadcast::channel(/*capacity*/ 64).0;
        let initial_generation = uuid::Uuid::new_v4();
        if matches!(
            &app_server_target,
            AppServerTarget::LocalDaemon { .. } | AppServerTarget::Embedded
        ) && !crate::uses_remote_workspace_or_environment(
            &app_server_target,
            environment_manager.as_ref(),
        ) && let Err(error) = app_server
            .start_dynamic_tool_mcp(
                config.clone(),
                crate::worktree_startup::WorktreeSourceConfig {
                    cli_overrides: cli_kv_overrides.clone(),
                    options: codex_config::ConfigLoadOptions {
                        loader_overrides: loader_overrides.clone(),
                        cloud_config_bundle: cloud_config_bundle.clone(),
                        ..Default::default()
                    },
                },
                local_settings.workspace_enabled(&config),
                saved_openings
                    .tx
                    .for_connection(app_server.backend_id(), initial_generation),
                dynamic_tool_status_updates.clone(),
            )
            .await
        {
            tracing::warn!(%error, "TUI task delegation is unavailable without its MCP server");
        }
        let mut provider_writes = HashMap::new();
        let model_catalog = Arc::new(
            ModelCatalog::from_catalogs(app_server.catalogs.clone())
                .for_backend(app_server.backend_id(), &mut provider_writes)
                .with_collaboration_modes(bootstrap.collaboration_modes),
        );
        let feedback_audience = bootstrap.feedback_audience;
        let auth_mode = bootstrap.auth_mode;
        let has_chatgpt_account = bootstrap.has_chatgpt_account;
        let has_codex_backend_auth = matches!(auth_mode, Some(TelemetryAuthMode::Chatgpt));
        let requires_openai_auth = bootstrap.requires_openai_auth;
        let status_account_display = bootstrap.status_account_display.clone();
        let initial_plan_type = bootstrap.plan_type;
        let session_telemetry = SessionTelemetry::new(
            ThreadId::new(),
            model.as_deref().unwrap_or_default(),
            model.as_deref().unwrap_or_default(),
            /*account_id*/ None,
            bootstrap.account_email.clone(),
            auth_mode,
            codex_login::default_client::originator().value,
            log_user_prompt,
            user_agent(),
            serde_json::from_value(serde_json::json!("cli"))
                .unwrap_or_else(|err| panic!("cli session source should deserialize: {err}")),
        );
        if local_settings
            .tui
            .status_line
            .as_ref()
            .is_some_and(|cmd| !cmd.is_empty())
        {
            session_telemetry.counter("codex.status_line", /*inc*/ 1, &[]);
        }

        let status_line_invalid_items_warned = Arc::new(AtomicBool::new(false));
        let terminal_title_invalid_items_warned = Arc::new(AtomicBool::new(false));
        let workspace_command_runner: WorkspaceCommandRunner = Arc::new(
            AppServerWorkspaceCommandRunner::new(app_server.request_handle()),
        );
        let enhanced_keys_supported = tui.enhanced_keys_supported();
        let wait_for_initial_session_configured =
            Self::should_wait_for_initial_session(&session_selection);
        let should_prompt_for_paused_goal_after_startup_resume =
            Self::should_prompt_for_paused_goal_after_startup_resume(
                &session_selection,
                &initial_prompt,
                &initial_images,
            );
        let mut offer_recap = matches!(&session_selection, SessionSelection::StartFresh)
            && initial_prompt.is_none()
            && initial_images.is_empty()
            && tui.is_alt_screen_enabled()
            && !crate::uses_remote_workspace_or_environment(
                &app_server_target,
                &environment_manager,
            );
        let thread_and_widget_started_at = Instant::now();
        let pending_startup_thread_start = matches!(
            &session_selection,
            SessionSelection::StartFresh | SessionSelection::Exit
        );
        let mut start_in_agents_overview =
            matches!(&session_selection, SessionSelection::AgentsOverview);
        let mut view = ThreadOpenState::default();
        // Keep post-bootstrap launch choices (e.g. --search) for the initial thread.
        let scoped = initial_permission_config.map(|preset| {
            let mut scoped = Box::new(config.clone());
            scoped.permissions = preset.permissions;
            scoped.approvals_reviewer = preset.approvals_reviewer;
            scoped.workspace_roots = preset.workspace_roots;
            scoped
        });
        let initial_config = scoped.as_deref().unwrap_or(&config);
        let resuming_thread = matches!(&session_selection, SessionSelection::Resume(_));
        let forking_thread =
            matches!(&session_selection, SessionSelection::Fork(_)) && managed_worktree.is_none();
        let provider_fallback = launch_choices.provider_fallback.clone();
        let (mut chat_widget, initial_started_thread) = match session_selection {
            SessionSelection::StartFresh
            | SessionSelection::Exit
            | SessionSelection::AgentsOverview => {
                if !start_in_agents_overview {
                    spawn_startup_thread_start(
                        &app_server,
                        local_settings.clone(),
                        initial_config.clone(),
                        launch_choices.clone(),
                        app_event_tx.clone(),
                        managed_worktree.clone(),
                        backend_preference_context.clone(),
                    );
                    // A replacement daemon owns its defaults. Retry only explicit choices.
                    if !launch_choices.accepted_model_migration {
                        (launch_choices.model, launch_choices.effort) = retry_model;
                        launch_choices.provider_fallback = None;
                    }
                }
                // Count a startup tooltip once the initial chat widget can render it.
                let owned_screen = tui.is_owned_screen();
                let startup_tooltip_override = if start_in_agents_overview {
                    None
                } else {
                    match startup_draft
                        .run_until(
                            tui,
                            prepare_startup_tooltip_override(
                                &mut local_settings,
                                &available_models,
                                is_first_run,
                                owned_screen,
                                model.as_deref(),
                            ),
                        )
                        .await
                    {
                        Ok(tooltip_override) => tooltip_override,
                        Err(err) => {
                            return shutdown_on_startup_error(app_server, &mut other_backends, err)
                                .await;
                        }
                    }
                };
                let init = crate::chatwidget::ChatWidgetInit {
                    local_settings: local_settings.clone(),
                    config: config.clone(),
                    frame_requester: tui.frame_requester(),
                    app_event_tx: app_event_tx.clone(),
                    workspace_command_runner: Some(workspace_command_runner.clone()),
                    initial_user_message: crate::chatwidget::create_initial_user_message(
                        initial_prompt.clone(),
                        initial_images.clone(),
                        // CLI prompt args are plain strings, so they don't provide element ranges.
                        Vec::new(),
                    ),
                    enhanced_keys_supported,
                    has_chatgpt_account,
                    requires_openai_auth,
                    has_codex_backend_auth,
                    model_catalog: model_catalog.clone(),
                    feedback: feedback.clone(),
                    is_first_run,
                    status_account_display: status_account_display.clone(),
                    initial_plan_type,
                    model: model.clone(),
                    startup_tooltip_override,
                    status_line_invalid_items_warned: status_line_invalid_items_warned.clone(),
                    terminal_title_invalid_items_warned: terminal_title_invalid_items_warned
                        .clone(),
                    session_telemetry: session_telemetry.clone(),
                };
                let mut chat_widget = ChatWidget::new_with_app_event(init);
                chat_widget.set_queue_submissions_until_session_configured(
                    /*queue*/ !start_in_agents_overview,
                );
                (chat_widget, None)
            }
            SessionSelection::Resume(target_session) => {
                let permissions = if has_preset {
                    crate::resume_permissions::ResumePermissions::PRESET
                } else {
                    crate::resume_permissions::ResumePermissions::from_overrides(
                        &config,
                        &harness_overrides,
                    )
                };
                if app_server_target.thread_params_mode()
                    == crate::app_server_session::ThreadParamsMode::Remote
                    && permissions != Default::default()
                {
                    return shutdown_on_startup_error(
                        app_server,
                        &mut other_backends,
                        color_eyre::eyre::eyre!(
                            "Permission overrides are not supported when resuming a remote task."
                        ),
                    )
                    .await;
                }
                if let Some(history_mode) = target_session.history_mode {
                    app_server.remember_thread_history_mode(target_session.thread_id, history_mode);
                }
                let model_settings = config_persistence::resume_model_settings_for_overrides(
                    &config,
                    &harness_overrides,
                    Some(&launch_choices),
                );
                let additions = &harness_overrides.additional_writable_roots;
                // Resume can dispatch queued work or unarchive the thread before we see its reply.
                if !additions.is_empty() {
                    let read = app_server
                        .thread_read(target_session.thread_id, /*include_turns*/ false);
                    let result = startup_try!(startup_draft.run_until(tui, read).await);
                    let parent = startup_try!(result);
                    let saved = parent.cwd.as_path();
                    let confirmed = matches!(parent.environments.as_deref(), Some([env])
                        if env.environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID
                            && (!additions.iter().any(|dir| dir == saved)
                                || startup_config_cwd(initial_config, &app_server, &app_server_target, Some(saved)) == saved)
                            && additions.iter().all(|dir| env.runtime_workspace_roots.iter()
                                .any(|root| root.as_path() == dir)));
                    if !confirmed || permissions.workspace_roots || permissions.profile {
                        let error = color_eyre::eyre::eyre!(
                            "Cannot confirm --add-dir in the current workspace before resuming."
                        );
                        return shutdown_on_startup_error(app_server, &mut other_backends, error)
                            .await;
                    }
                }
                let resumed = match startup_draft
                    .run_until(
                        tui,
                        app_server.resume_thread_with_permission_overrides(
                            &local_settings,
                            initial_config.clone(),
                            target_session.thread_id,
                            model_settings.clone(),
                            permissions,
                        ),
                    )
                    .await
                {
                    Ok(Ok(resumed)) => Ok(resumed),
                    Ok(Err(err))
                        if additions.is_empty()
                            && !permissions.confirm_preset
                            && let Some(restriction) =
                                ThreadOpenState::from_error(&err, target_session.thread_id)
                            && (app_server.thread_params_mode()
                                == crate::ThreadParamsMode::Cloud
                                || !crate::session_start::is_archived_session_error(
                                    &err,
                                    target_session.thread_id,
                                )) =>
                    {
                        view = restriction;
                        match startup_draft
                            .run_until(
                                tui,
                                crate::boxed_future!(view.read_history(
                                    &mut app_server,
                                    &config,
                                    &local_settings,
                                    target_session.thread_id,
                                )),
                            )
                            .await
                        {
                            Ok(result) => result,
                            Err(err) => {
                                return shutdown_on_startup_error(
                                    app_server,
                                    &mut other_backends,
                                    err,
                                )
                                .await;
                            }
                        }
                    }
                    Ok(resumed) => resumed,
                    Err(err) => {
                        return shutdown_on_startup_error(app_server, &mut other_backends, err)
                            .await;
                    }
                };
                let resumed = if !view.is_interactive() {
                    match resumed {
                        Ok(resumed) => Some(resumed),
                        Err(err) => {
                            return shutdown_on_startup_error(app_server, &mut other_backends, err)
                                .await;
                        }
                    }
                } else {
                    let action = SessionStartAction::Resume(model_settings, permissions);
                    let resumed = complete_session_start(
                        &mut app_server,
                        SessionStartConfig {
                            config: initial_config,
                            local_settings: &local_settings,
                        },
                        &target_session,
                        action.clone(),
                        resumed,
                        async || {
                            startup_draft.flush_pending_events(tui).await?;
                            run_unarchive_prompt(tui, target_session.thread_id, action).await
                        },
                    )
                    .await;
                    match startup_try!(resumed) {
                        SessionStartOutcome::Started(started) => Some(*started),
                        SessionStartOutcome::CommandCenter => None,
                        SessionStartOutcome::Exit => {
                            return Ok(
                                cancel_startup_sessions(app_server, &mut other_backends).await
                            );
                        }
                    }
                };
                if let Some(thread) = &resumed {
                    startup_try!(confirm_added_directories(&thread.session, additions));
                }
                let init = crate::chatwidget::ChatWidgetInit {
                    local_settings: local_settings.clone(),
                    config: config.clone(),
                    frame_requester: tui.frame_requester(),
                    app_event_tx: app_event_tx.clone(),
                    workspace_command_runner: Some(workspace_command_runner.clone()),
                    initial_user_message: crate::chatwidget::create_initial_user_message(
                        initial_prompt.clone(),
                        initial_images.clone(),
                        // CLI prompt args are plain strings, so they don't provide element ranges.
                        Vec::new(),
                    )
                    .filter(|_| resumed.is_some()),
                    enhanced_keys_supported,
                    has_chatgpt_account,
                    requires_openai_auth,
                    has_codex_backend_auth,
                    model_catalog: model_catalog.clone(),
                    feedback: feedback.clone(),
                    is_first_run,
                    status_account_display: status_account_display.clone(),
                    initial_plan_type,
                    model: config.model.clone(),
                    startup_tooltip_override: None,
                    status_line_invalid_items_warned: status_line_invalid_items_warned.clone(),
                    terminal_title_invalid_items_warned: terminal_title_invalid_items_warned
                        .clone(),
                    session_telemetry: session_telemetry.clone(),
                };
                (ChatWidget::new_with_app_event(init), resumed)
            }
            SessionSelection::Fork(target_session) => {
                // A managed CLI checkout already has its own launch configuration. The server
                // cannot inspect a cold parent's policy and roots without activating it.
                if has_preset
                    && app_server_target.thread_params_mode()
                        == crate::app_server_session::ThreadParamsMode::Remote
                {
                    return shutdown_on_startup_error(
                        app_server,
                        &mut other_backends,
                        color_eyre::eyre::eyre!(
                            "Permission overrides are not supported when forking a remote task."
                        ),
                    )
                    .await;
                }
                let permission_mode = if has_preset {
                    crate::app_server_session::ForkPermissionMode::OverrideFromCurrentConfig
                } else if managed_worktree.is_some() {
                    crate::app_server_session::ForkPermissionMode::Worktree(
                        harness_overrides.approvals_reviewer.or_else(|| {
                            crate::app_server_session::launch_value(
                                &config.config_layer_stack,
                                "approvals_reviewer",
                            )?
                            .clone()
                            .try_into()
                            .ok()
                        }),
                    )
                } else {
                    crate::app_server_session::ForkPermissionMode::Launch(startup_try!(
                        crate::resume_permissions::ForkPermissions::from_overrides(
                            &config,
                            &harness_overrides,
                        )
                    ))
                };
                session_telemetry.counter(
                    "codex.thread.fork",
                    /*inc*/ 1,
                    &[("source", "cli_subcommand")],
                );
                let forked = match startup_draft
                    .run_until(
                        tui,
                        app_server.fork_thread_with_permission_mode(
                            &local_settings,
                            initial_config.clone(),
                            target_session.thread_id,
                            permission_mode.clone(),
                        ),
                    )
                    .await
                {
                    Ok(forked) => forked,
                    Err(err) => {
                        return shutdown_on_startup_error(app_server, &mut other_backends, err)
                            .await;
                    }
                };
                let action = SessionStartAction::Fork(permission_mode);
                let forked = complete_session_start(
                    &mut app_server,
                    SessionStartConfig {
                        config: initial_config,
                        local_settings: &local_settings,
                    },
                    &target_session,
                    action.clone(),
                    forked,
                    async || {
                        startup_draft.flush_pending_events(tui).await?;
                        run_unarchive_prompt(tui, target_session.thread_id, action).await
                    },
                )
                .await;
                let forked = match startup_try!(forked) {
                    SessionStartOutcome::Started(started) => Some(*started),
                    SessionStartOutcome::CommandCenter => None,
                    SessionStartOutcome::Exit => {
                        return Ok(cancel_startup_sessions(app_server, &mut other_backends).await);
                    }
                };
                if let Some(forked) = &forked {
                    if let Some(worktree) = managed_worktree.as_ref()
                        && let Err(err) = worktree.bind(forked.session.thread_id)
                    {
                        return shutdown_on_startup_error(app_server, &mut other_backends, err)
                            .await;
                    }
                    if config.model_reasoning_effort.is_none() {
                        config.model_reasoning_effort = forked.session.reasoning_effort.clone();
                    }
                }
                let init = crate::chatwidget::ChatWidgetInit {
                    local_settings: local_settings.clone(),
                    config: config.clone(),
                    frame_requester: tui.frame_requester(),
                    app_event_tx: app_event_tx.clone(),
                    workspace_command_runner: Some(workspace_command_runner.clone()),
                    initial_user_message: crate::chatwidget::create_initial_user_message(
                        initial_prompt.clone(),
                        initial_images.clone(),
                        // CLI prompt args are plain strings, so they don't provide element ranges.
                        Vec::new(),
                    )
                    .filter(|_| forked.is_some()),
                    enhanced_keys_supported,
                    has_chatgpt_account,
                    requires_openai_auth,
                    has_codex_backend_auth,
                    model_catalog: model_catalog.clone(),
                    feedback: feedback.clone(),
                    is_first_run,
                    status_account_display: status_account_display.clone(),
                    initial_plan_type,
                    model: config.model.clone(),
                    startup_tooltip_override: None,
                    status_line_invalid_items_warned: status_line_invalid_items_warned.clone(),
                    terminal_title_invalid_items_warned: terminal_title_invalid_items_warned
                        .clone(),
                    session_telemetry: session_telemetry.clone(),
                };
                (ChatWidget::new_with_app_event(init), forked)
            }
        };
        let startup_session_cancelled = initial_started_thread.is_none()
            && !pending_startup_thread_start
            && !start_in_agents_overview;
        if startup_session_cancelled {
            start_in_agents_overview = true;
        }
        chat_widget.note_rendered_width(tui.terminal.last_known_screen_size.width);
        if pending_startup_thread_start && !start_in_agents_overview {
            chat_widget
                .empty_state_animation
                .borrow_mut()
                .continue_from(&mut startup_draft.blossom.borrow_mut());
        }
        chat_widget.statusline_feature_enabled = statusline_feature_enabled;
        chat_widget.remote_connection = remote_connection;
        chat_widget.snapshot_local_images = app_server_target.uses_remote_workspace();
        chat_widget.thread_params_mode = app_server.thread_params_mode();
        chat_widget.app_server_path_convention = app_server.path_convention();
        chat_widget.pending_cloud_turn_settings = app_server.pending_cloud_turn_settings();
        chat_widget.set_local_worktree_operations(!crate::uses_remote_workspace_or_environment(
            &app_server_target,
            environment_manager.as_ref(),
        ));
        let thread_and_widget_ms = thread_and_widget_started_at.elapsed().as_millis();
        chat_widget.windows_sandbox_local_server = !app_server_target.uses_remote_workspace()
            && app_server.app_server_platform_os() == Some("windows");
        chat_widget.windows_sandbox_host = if app_server_target.uses_remote_workspace() {
            WindowsSandboxHost::Remote
        } else {
            initial_started_thread
                .as_ref()
                .map_or(WindowsSandboxHost::Unknown, |started| {
                    started.session.windows_sandbox_host
                })
        };
        // This launch warning belongs to the TUI, independent of picker/trust client replacement.
        if let Some(warning) = daemon_startup_warning {
            app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
                history_cell::StartupWarningsCell::new(vec![warning]),
            )));
        }
        let file_search =
            FileSearchManager::new(config.cwd.to_path_buf(), chat_widget.event_sender().clone());
        let runtime_keymap = RuntimeKeymap::for_session(
            &local_settings.tui.keymap,
            local_settings.workspace_enabled(&config),
        )
        .map_err(|err| {
            color_eyre::eyre::eyre!(
                "Invalid `tui.keymap` configuration: {err}\n\
Fix the config and retry.\n\
See the Codex keymap documentation for supported actions and examples."
            )
        });
        let runtime_keymap = startup_try!(runtime_keymap);
        #[cfg(not(debug_assertions))]
        let upgrade_version = crate::updates::get_upgrade_version(
            &local_settings,
            environment_manager.http_client_factory().network_policy(),
        );

        let agents_overview =
            agents_overview::AgentsOverviewState::new(local_settings.tui.agents_overview_grouping);
        let mut app = Self {
            statusline_picker: None,
            statusline_metrics,
            provider_writes,
            feature_write_lock: Arc::default(),
            voice_settings_pending: false,
            config_notification_test_generation: 0,
            config_notification_test_pending: None,
            model_catalog,
            session_telemetry: session_telemetry.clone(),
            terminal_size_tags: tui.terminal_size_tags.clone(),
            backend_event_generations: HashMap::from([(
                app_server.backend_id(),
                initial_generation,
            )]),
            app_event_tx,
            model_offers: Default::default(),
            thread_views: ThreadViews::new(app_server.backend_id(), chat_widget),
            workspace_command_runner: Some(workspace_command_runner),
            backend_preference_context,
            config,
            local_settings,
            realtime_call_client: Arc::default(),
            launch_cwd,
            runtime_working_directory_override: None,
            cli_kv_overrides,
            harness_overrides,
            loader_overrides,
            cloud_config_bundle,
            runtime_approval_policy_override: None,
            runtime_approvals_reviewer_override: None,
            runtime_permission_profile_override: None,
            file_search,
            enhanced_keys_supported,
            keymap: runtime_keymap,
            key_chord_matcher: KeyChordMatcher::default(),
            routed_key_activation: None,
            conversation_frame: Default::default(),
            overlay: None,
            retained_analytics: None,
            pending_thread_switch_resets: 0,
            pending_input_drain: None,
            status_line_invalid_items_warned: status_line_invalid_items_warned.clone(),
            terminal_title_invalid_items_warned: terminal_title_invalid_items_warned.clone(),
            feedback: feedback.clone(),
            tui_log_dir: Arc::new(tui_log_dir.into()),
            feedback_audience,
            environment_manager,
            app_server_target,
            pending_right_click_paste: None,
            right_click_paste_environment: super::right_click_paste::PasteEnvironment::detect(),
            reconnect: ReconnectState {
                seen_version_notice: initial_server_version_notice
                    .as_ref()
                    .map(|(_, key)| key.clone()),
                ..Default::default()
            },
            daemon_cli_executable,
            pending_update_action: None,
            daemon_restart: None,
            remote_control_pending: false,
            pending_shutdown_exit_thread_id: None,
            windows_sandbox: WindowsSandboxState {
                prompt_after_trust: should_prompt_windows_sandbox_nux_at_startup
                    || startup_defaults.prompt_windows_sandbox,
                ..Default::default()
            },
            threads: Default::default(),
            background_voice: None,
            cloud_title_shutdown: Default::default(),
            backend_registry: super::backend_registry::BackendRegistry::new(
                std::iter::once(&app_server)
                    .chain(&other_backends)
                    .filter(|backend| {
                        backend.thread_params_mode() == crate::ThreadParamsMode::Cloud
                    })
                    .map(AppServerSession::backend_id)
                    .collect(),
            ),
            navigation: Default::default(),
            agents_overview,
            saved_openings,
            model_preview_load: None,
            zoomed_thread: None,
            exact_sidebar_width: None,
            divider_drag: None,
            pane_resize: None,
            passive_link_drag: None,
            sidebar_press: None,
            dynamic_tool_status_updates,
            pending_startup_thread_start,
            pending_server_version_notice: if pending_startup_thread_start {
                initial_server_version_notice
                    .as_ref()
                    .map(|(notice, _)| notice.clone())
            } else {
                None
            },
            pending_open_resume_picker: false,
            pending_working_directory_change: None,
            pending_start_managed_worktree: None,
            pending_managed_worktree_creation: false,
            pending_managed_worktree_created: None,
            pending_managed_worktree_transition: None,
            pending_managed_worktree_attach: None,
            startup_protected_input_boundary: true,
            startup_pending_protected_request: false,
            account_email_request_id: None,
            rate_limit_hard_stop_generation: 0,
            rate_limit_refresh_state: Default::default(),
            pending_mcp_login_start: None,
            active_mcp_login_ids: HashMap::new(),
            pending_toggles: Default::default(),
            #[cfg(test)]
            _test_codex_home: None,
        };
        app.provider_fallback = provider_fallback;
        if tui.is_owned_screen()
            && app.right_click_paste_environment.wsl
            && app.right_click_paste_environment.allows(
                app.local_settings.tui.right_click_paste,
                app.local_settings.transcript_mode,
            )
        {
            // Prewarm WSL interop off the UI thread, without accessing clipboard contents.
            let _ = tui.clipboard.warm_text_reader(tui.frame_requester());
        }
        // The confirmed server settings own the first turn. Replaying a different
        // launch profile here could undo the preset. /new reloads the launch flags.
        if fresh_start || start_in_agents_overview {
            app.prepare_fresh_permission_overrides(scoped.as_deref());
        } else if !has_preset && !forking_thread {
            app.remember_launch_permissions();
        }
        if !tui.is_terminal_focused() {
            app.recap.note_focus_lost(Instant::now());
        }
        let _ =
            app.initialize_server_version_notice(CODEX_CLI_VERSION, app_server.server_version());
        if initial_server_version_notice.is_none() {
            app.update_server_version_overview_notice(
                CODEX_CLI_VERSION,
                /*server_version*/ None,
            );
        }
        // The MCP bridge and dynamic tools share the persistent completion mailbox.
        app.backend_registry.cloud_task_routing = app.saved_openings.tx.cloud_task_routing.clone();
        app.backend_registry.connect(&app_server);
        if let Some(started) = &initial_started_thread {
            app.backend_registry
                .observe(app_server.backend_id(), started.session.thread_id);
        }
        for session in &other_backends {
            app.backend_registry.connect(session);
        }
        if start_in_agents_overview {
            app.open_agents_overview(&app_server);
        } else {
            app.refresh_agents_overview_threads(&app_server);
        }
        if let Some(entry) = startup_hooks_browser {
            app.chat_widget.open_hooks_browser(entry);
        }
        app.update_visible_history_rows(tui.terminal.last_known_screen_size);
        let initial_session_started_at = Instant::now();
        let mut resumed_welcome = None;
        if let Some(started) = initial_started_thread {
            let thread_id = started.session.thread_id;
            app.chat_widget
                .set_task_mentions_enabled(started.task_tools_available);
            if started.blocks_direct_input {
                app.mark_primary_thread_parent_owned(thread_id);
            }
            view.prepare_widget(&mut app.chat_widget);
            match startup_draft
                .run_until(
                    tui,
                    app.enqueue_primary_thread_session(started.session, started.turns),
                )
                .await
            {
                Ok(result) => startup_try!(result),
                Err(err) => {
                    return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
                }
            }
            app.remember_attached_host_project(&app_server);
            if view.is_interactive() && app.scrollback_side_chats_enabled() && resuming_thread {
                app.refresh_saved_chats(&app_server, thread_id);
            }
            view.apply(&mut app, thread_id);
            if view.is_interactive() && resuming_thread {
                resumed_welcome = Some(thread_id);
            }
            if view.is_interactive()
                && should_prompt_for_paused_goal_after_startup_resume
                && let Err(err) = startup_draft
                    .run_until(
                        tui,
                        app.maybe_prompt_resume_paused_goal_after_resume(
                            &mut app_server,
                            thread_id,
                        ),
                    )
                    .await
            {
                return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
            }
        }
        if !start_in_agents_overview
            && !pending_startup_thread_start
            && let Some((notice, _)) = &initial_server_version_notice
        {
            app.app_event_tx.send(AppEvent::InsertHistoryCell(Box::new(
                history_cell::new_server_version_warning(notice.clone()),
            )));
        }
        let initial_session_ms = initial_session_started_at.elapsed().as_millis();

        if let Err(err) = startup_draft.flush_pending_events(tui).await {
            return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
        }
        if Self::should_handle_active_thread_events(
            wait_for_initial_session_configured,
            app.has_queued_thread_events(),
        ) && let Err(err) = app.drain_active_thread_events(tui).await
        {
            return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
        }
        if app_event_rx.is_empty()
            && !app.has_queued_startup_protected_request()
            && !app.startup_pending_protected_request
            && !app.chat_widget.has_active_view()
            && !app.chat_widget.has_pending_protected_request()
            && let Err(err) = startup_draft.flush_pending_paste_newline(tui).await
        {
            return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
        }
        // Keep cancelled resume/fork text editable, but never carry confirmation to another session.
        let mut pending_startup_submission =
            startup_draft.take_submission_intent() && !startup_session_cancelled;
        if pending_startup_submission || startup_session_cancelled {
            resumed_welcome = None;
        }
        let mut pending_startup_draft = Some(startup_draft.into_draft());
        offer_recap &= !pending_startup_submission
            && !pending_startup_draft
                .as_ref()
                .is_some_and(|draft| draft.last_composer_activity_at.is_some());
        if app_event_rx.is_empty() && !app.has_queued_startup_protected_request() {
            app.chat_widget.restore_startup_input_when_ready(
                &mut pending_startup_draft,
                &mut pending_startup_submission,
            );
        }

        let mut terminal_color_probe_pending = true;
        if app.ready_for_terminal_color_probe(!app_event_rx.is_empty()) {
            app.probe_startup_colors(tui);
            terminal_color_probe_pending = false;
        }

        let event_stream_started_at = Instant::now();
        tui.schedule_screen_size_recheck(Duration::ZERO);
        if let Err(err) = app.render_startup_frame(tui, &app_event_rx) {
            return shutdown_on_startup_error(app_server, &mut other_backends, err).await;
        }
        let mut tui_events = tui.input_stream();
        tracing::info!(
            duration_ms = %(startup_elapsed_before_app + startup_started_at.elapsed()).as_millis(),
            bootstrap_ms = %bootstrap_ms,
            thread_and_widget_ms = %thread_and_widget_ms,
            initial_session_ms = %initial_session_ms,
            event_stream_ms = %event_stream_started_at.elapsed().as_millis(),
            "tui startup initial frame scheduled"
        );
        app.refresh_startup_skills(&app_server);
        // Kick off a non-blocking rate-limit prefetch so the first `/status`
        // already has data and available reset credits can be surfaced, without
        // delaying the initial frame render.
        if requires_openai_auth && has_chatgpt_account {
            crate::security_setup::prefetch(
                &app.config,
                &app_server,
                app.app_event_tx.clone(),
                app.chat_widget.security_setup_request_id,
            );
        }
        if app.rate_limit_source() == Some(RateLimitSource::Account) {
            let reset_hint_request_id = app.chat_widget.start_rate_limit_reset_startup_check();
            app.refresh_rate_limits(
                &app_server,
                RateLimitRefreshOrigin::StartupPrefetch {
                    reset_hint_request_id,
                },
            );
        }

        let mut last_screen_size = tui.terminal.last_known_screen_size;
        let mut settled_size_tags = crate::terminal_size_telemetry::tags(last_screen_size);
        let mut pending_resize: Option<(ratatui::layout::Size, Instant)> = None;
        let mut cloud_inventory_poll = tokio::time::interval(Duration::from_secs(/*secs*/ 10));
        cloud_inventory_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cloud_inventory_owner = None;
        let mut waiting_for_initial_session_configured = wait_for_initial_session_configured;
        let mut waiting_for_initial_session_header = true;

        #[cfg(not(debug_assertions))]
        let pre_loop_exit_reason = if let Some(latest_version) = upgrade_version {
            let control = Box::pin(app.handle_event(
                tui,
                &mut app_server,
                AppEvent::InsertHistoryCell(Box::new(UpdateAvailableHistoryCell::new(
                    latest_version,
                    crate::update_action::get_update_action(),
                ))),
            ))
            .await;
            match startup_try!(control) {
                AppRunControl::Continue => None,
                AppRunControl::Exit(exit_reason) => Some(exit_reason),
            }
        } else {
            None
        };
        #[cfg(debug_assertions)]
        let pre_loop_exit_reason: Option<ExitReason> = None;

        let mut backends =
            super::backend_sessions::BackendSessions::from_initial(app_server, other_backends);
        if matches!(
            app.app_server_target,
            AppServerTarget::Embedded | AppServerTarget::LocalDaemon { .. }
        ) {
            backends.set_preference_key(app.selected_backend_id(), "local");
        }

        let discovered_cloud_id = crate::backend_id::BackendId::new();
        let mut parked_side_completions = HashMap::<_, Vec<AppEvent>>::new();
        let mut previous_owner = app.selected_backend_id();
        let mut previous_view = app.chat_widget.view_id().clone();
        let update_shutdown = CancellationToken::new();
        let mut notice_poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut displayed_notice = None;

        let exit_reason_result = if let Some(exit_reason) = pre_loop_exit_reason {
            Ok(exit_reason)
        } else {
            // Keep the listener across select iterations so signals can arrive between waits.
            let mut ctrl_c = {
                #[cfg(unix)]
                let listener =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
                #[cfg(windows)]
                let listener = tokio::signal::windows::ctrl_c();
                listener
                    .inspect_err(|err| tracing::warn!("failed to handle Ctrl+C: {err}"))
                    .ok()
            };
            // Only poll completions here. Drop these tasks before shutting down the backends.
            let fetch_notice = |session: &AppServerSession| {
                Task::spawn(crate::gateway_organization_notice::read(
                    session.request_handle(),
                ))
            };
            let mut notice_fetch = Some(fetch_notice(
                backends.session_at(backends.registered_slot(previous_owner)),
            ));
            let mut cloud_discovery = None;
            let mut candidate = None;
            let mut cloud_login = None;
            let mut cloud_environment_picker = None;
            let mut reconnect = None;
            // Leave the hint for stderr if startup fails or the user exits from Agents.
            let mut awaiting_first_chat = true;
            loop {
                if std::mem::take(&mut backends.rediscover_cloud) {
                    candidate = None;
                    cloud_login = None;
                    cloud_discovery = discover_cloud.as_mut().map(|start| Task::spawn(start()));
                }
                if awaiting_first_chat && app.ready_for_migration_hint() {
                    awaiting_first_chat = false;
                    if let Some(hint) = crate::startup_recovery::take_migration_hint() {
                        app.insert_history_cell(
                            tui,
                            Box::new(history_cell::StartupWarningsCell::new(vec![hint])),
                        );
                    }
                }
                // Wait until startup RPCs have finished and we can reconnect after a restart.
                if check_daemon_update
                    && !app.pending_startup_thread_start
                    && !app.reconnect.offline
                {
                    check_daemon_update = false;
                    *daemon_update_task = Some(tokio::spawn(
                        codex_app_server_daemon::request_background_update_check(
                            update_shutdown.clone().cancelled_owned(),
                        ),
                    ));
                }
                if managed_worktree.is_some()
                    && let Some((_, id)) = app.threads.overview.unused_startup_thread.take()
                {
                    // The startup session owns the explicitly requested worktree.
                    app.threads.overview.established_tasks.insert(id);
                    app.repaint_agents_overview();
                }
                app.release_abandoned_startup(&mut backends).await;
                app.record_main_view();
                if let Some(direction) = app.navigation.pending.take() {
                    match Box::pin(app.navigate_views(tui, &mut backends, direction)).await {
                        Ok(AppRunControl::Continue) => {}
                        Ok(AppRunControl::Exit(reason)) => break Ok(reason),
                        Err(err) if app.recover_transport_error(&err) => {}
                        Err(err) => break Err(err),
                    }
                    if app.chat_widget.has_active_modal()
                        && let Err(err) = app.render_startup_frame(tui, &app_event_rx)
                    {
                        break Err(err);
                    }
                    continue;
                }
                let displayed_owner = app.selected_backend_id();
                let displayed_session = backends.registered_slot(displayed_owner);
                app.refresh_model_policy(backends.session_at(displayed_session));
                if previous_owner != displayed_owner {
                    let slot = backends.registered_slot(previous_owner);
                    if reconnect.take().is_some() || !backends.accepts_requests(slot) {
                        app.backend_disconnected(&mut backends, previous_owner);
                    }
                    previous_owner = displayed_owner;
                    app.chat_widget
                        .sync_gateway_organization_notice(/*notice*/ None);
                    displayed_notice = None;
                    gateway_notices_enabled = false;
                    notice_fetch = Some(fetch_notice(backends.session_at(displayed_session)));
                }
                if app.chat_widget.view_id() != &previous_view
                    && let Some(parent) = app.sidebar_parent()
                {
                    app.recover_parked_fork(parent).await;
                }
                if let Some(params) = app
                    .chat_widget
                    .sync_gateway_organization_notice(displayed_notice.as_mut())
                {
                    let handle = backends.session_at(displayed_session).request_handle();
                    tokio::spawn(async move {
                        if let Err(error) =
                            crate::gateway_organization_notice::dismiss(handle, params).await
                        {
                            tracing::warn!(%error, "could not save announcement dismissal");
                        }
                    });
                }
                if let Some(events) = parked_side_completions.remove(&displayed_owner) {
                    for event in events {
                        app.app_event_tx.send(event);
                    }
                }
                backends.replay_ready_side_startup(&app);
                let multi_backend = app.cloud_navigation_active();
                let alternate = (multi_backend && backends.is_listening(displayed_owner))
                    .then(|| backends.next_listening_backend(displayed_owner))
                    .flatten();
                app.chat_widget.has_alternate_backend = alternate.is_some();
                let local_session = backends.local_slot();
                app.chat_widget.has_local_app_server = local_session.is_some();
                let draft = multi_backend.then(|| app.backend_draft()).flatten();
                let next_backend = draft.and(alternate);
                let current_label = next_backend.and_then(|_| {
                    backends.displayed_name(displayed_session, &app.app_server_target)
                });
                let cloud_draft = draft.filter(|_| {
                    app.app_server_target == AppServerTarget::Cloud
                        && backends.is_listening(displayed_owner)
                });
                let environment_name = cloud_draft.map(|id| {
                    app.threads
                        .overview
                        .draft_cloud_environments
                        .get(&id)
                        .filter(|(owner, _)| *owner == displayed_owner)
                        .map(|(_, env)| {
                            crate::terminal_title::sanitize_terminal_title(
                                &env.name,
                                crate::terminal_title::TitleEncoding::Unicode,
                            )
                        })
                        .unwrap_or_else(|| "Default".into())
                });
                app.chat_widget
                    .set_new_backend_control(current_label, environment_name);
                if !backends.is_listening(displayed_owner)
                    && !app.pending_startup_thread_start
                    && !app.reconnect.offline
                {
                    app.begin_reconnect();
                }
                // Reconnect can dismiss an overlay from the server-event path.
                if app.overlay.is_none() {
                    if !tui.is_owned_screen() && tui.is_alt_screen_active() {
                        app.close_transcript_overlay(tui);
                    } else if let Err(err) =
                        tui.set_mouse_capture(app.chat_widget.mouse_capture(tui.is_owned_screen()))
                    {
                        break Err(err.into());
                    }
                }
                if app.reconnect.cloud_resume.as_ref().is_some_and(|resume| {
                    resume.backend_id != displayed_owner
                        || Some(resume.thread_id) != app.current_displayed_thread_id()
                        || app.reconnect.offline
                }) {
                    app.reconnect.cloud_resume = None;
                }
                if app.pending_open_resume_picker && app.resume_picker_ready() {
                    app.pending_open_resume_picker = false;
                    match Box::pin(app.open_resume_picker_for_backends(tui, &mut backends)).await {
                        Ok(AppRunControl::Continue) => {}
                        Ok(AppRunControl::Exit(reason)) => break Ok(reason),
                        Err(err) if app.recover_transport_error(&err) => {}
                        Err(err) => break Err(err),
                    }
                    continue;
                }
                if let Some(pending) = app.pending_working_directory_change.take() {
                    Box::pin(app.finish_working_directory_change(
                        tui,
                        backends.session_at_mut(displayed_session),
                        pending,
                    ))
                    .await;
                    continue;
                }
                if let Some((mode, name)) = app.pending_start_managed_worktree.take() {
                    Box::pin(app.start_managed_worktree(
                        backends.session_at_mut(displayed_session),
                        mode,
                        name,
                    ))
                    .await;
                    continue;
                }
                // Complete the fork and widget attachment on separate fresh loop iterations.
                if let Some(attach) = app.pending_managed_worktree_attach.take() {
                    Box::pin(app.attach_working_directory(
                        tui,
                        backends.session_at_mut(displayed_session),
                        *attach,
                    ))
                    .await;
                    continue;
                }
                if let Some(transition) = app.pending_managed_worktree_transition.take() {
                    if let Err(error) = Box::pin(app.switch_to_managed_worktree(
                        tui,
                        backends.session_at_mut(displayed_session),
                        *transition,
                    ))
                    .await
                    {
                        app.chat_widget.add_error_message(error.to_string());
                    }
                    continue;
                }
                if let Some(created) = app.pending_managed_worktree_created.take() {
                    Box::pin(app.finish_managed_worktree(*created)).await;
                    continue;
                }
                if app.reconnect.offline && !app.reconnect.failed && reconnect.is_none() {
                    let presentation = app.reconnect.presentation;
                    let wait_for_drain =
                        app.pending_startup_thread_start && backends.is_listening(displayed_owner);
                    let attempt = crate::boxed_future!(
                        app.prepare_reconnect(backends.session_at(displayed_session))
                    );
                    reconnect = Some(Task::spawn(async move {
                        if let reconnect::ReconnectPresentation::Startup(deadline) = presentation
                            && wait_for_drain
                        {
                            tokio::time::sleep_until(deadline).await;
                            color_eyre::eyre::bail!(
                                "Automatic reconnect timed out waiting for the server to finish shutting down."
                            );
                        }
                        attempt.await
                    }));
                }
                if let Err(err) = app.protect_new_view_input(&mut previous_view, tui, &app_event_rx)
                {
                    break Err(err);
                }
                // Replay queues history and operations. A buffered closure must not switch
                // widgets before those app events have been applied.
                let has_deferred_view_events = !app.focus_updates.is_empty();
                let has_pending_app_events = has_deferred_view_events || !app_event_rx.is_empty();
                app.flush_cloud_feedback(tui, has_pending_app_events);
                // An installed stream can emit events before the install result is consumed.
                // Apply the recovered history before accepting those events.
                let paused_backend = ((app.reconnect.offline && !app.pending_startup_thread_start)
                    || app
                        .reconnect
                        .cloud_resume
                        .as_ref()
                        .is_some_and(super::resume_preparation::CloudResume::installing)
                    || (app.awaiting_side_replay(tui) && has_pending_app_events)
                    || (!matches!(app.app_server_target, AppServerTarget::Embedded)
                        && has_pending_app_events))
                    .then_some(displayed_owner);
                let initial_session_header_pending = waiting_for_initial_session_header
                    && app.root_thread_id().is_some()
                    && has_pending_app_events;
                let block_terminal_input_for_pending_startup_events =
                    (!matches!(app.app_server_target, AppServerTarget::Embedded)
                        && has_pending_app_events)
                        || initial_session_header_pending
                        || (pending_startup_draft.is_some()
                            || app.startup_protected_input_boundary)
                            && has_pending_app_events
                        || (!waiting_for_initial_session_configured
                            && app.has_queued_startup_protected_request());
                // An early scrollback frame can paint an empty composer before draft handoff.
                if !block_terminal_input_for_pending_startup_events
                    && pending_startup_draft.is_none()
                    && let Some(thread) = resumed_welcome.take()
                {
                    app.resume_welcome(backends.session_at_mut(displayed_session), thread)
                        .await;
                    tui.frame_requester().schedule_frame();
                }
                // The screen cache is physical geometry, not the inline viewport. This also
                // notices the final size after returning from a standalone nested screen.
                let size = tui.terminal.last_known_screen_size;
                if app.terminal_size_tags.labels.is_empty() {
                    pending_resize = None;
                    settled_size_tags = crate::terminal_size_telemetry::tags(size);
                } else if size != last_screen_size {
                    pending_resize =
                        Some((size, Instant::now() + Duration::from_secs(/*secs*/ 15)));
                }
                last_screen_size = size;
                let rate_limit_poll_deadline = app.rate_limit_poll_deadline();
                let cloud_owner = app
                    .visible_cloud_inventory_owner()
                    .filter(|&owner| backends.is_listening(owner));
                if cloud_inventory_owner != cloud_owner {
                    cloud_inventory_owner = cloud_owner;
                    cloud_inventory_poll.reset();
                }
                tui_events.coalesce_divider_drags = app.divider_drag.is_some();
                if let Some(reporter) = &mut tui.terminal_resume {
                    reporter.update_from_app(&app, &mut std::io::stdout()).await;
                }
                let draw_only = app.defer_input_for_editor();
                // Sample after queued work and event handlers have applied their state changes.
                app.chat_widget
                    .recheck_statusline_input(backends.session_at(displayed_session))
                    .await;
                let title_refresh = app.chat_widget.terminal_title_next_refresh;
                let verify = codex_app_server_client::CloudRequestHandle::preview_login_is_current;
                if let Some(key) = app.archived_cloud_selection() {
                    crate::boxed_future!(app.open_archived(tui, &mut backends, key, verify)).await;
                }
                app.update_cloud_rows(tui, &backends);
                let has_queued_thread_events = app.ready_thread_event().is_some();
                let can_read_terminal =
                    app.can_read_terminal_after_thread_switch(tui, &app_event_rx);
                let current_root = app.task_root;
                let thread_view = app.thread_views.current_mut();
                let control = wait::select! {
                    () = blank_release(&mut app.threads.overview, current_root) => {
                        AppRunControl::Continue
                    }
                    (key, result) = rows(&mut app.agents_overview.cloud_rows) => {
                        crate::boxed_future!(app.finish_cloud_row(tui, &mut backends, key, result)).await;
                        AppRunControl::Continue
                    }
                    _ = sleep_until(notice_poll_at), if gateway_notices_enabled
                        && notice_fetch.is_none() && tui.is_terminal_focused() => {
                        notice_fetch = Some(fetch_notice(backends.session_at(displayed_session)));
                        AppRunControl::Continue
                    }
                    Some(response) = task(&mut notice_fetch) => {
                        notice_poll_at = tokio::time::Instant::now() + Duration::from_secs(60);
                        gateway_notices_enabled = match &response {
                            Ok(response) => response.gateway.is_some(),
                            Err(_) => gateway_notices_enabled || crate::gateway_organization_notice::is_gateway_response(&response),
                        };
                        if let Ok(response) = response {
                            let pending = crate::gateway_organization_notice::pending(response);
                            if pending.as_ref().map(|notice| &notice.params)
                                != displayed_notice.as_ref().map(|notice| &notice.params) {
                                displayed_notice = pending;
                            }
                        }
                        AppRunControl::Continue
                    }

                    // Leave the previous frame visible and let other app work run between batches.
                    Some(transition) = drain(app.pending_input_drain) => {
                        app.finish_thread_input_drain(tui, transition);
                        AppRunControl::Continue
                    }
                    Some(()) = saved_chat(tui.terminal_resume.as_deref_mut()) => { AppRunControl::Continue }
                    Some(result) = joined(&mut app.daemon_restart) => {
                        app.daemon_restart = None;
                        if let Err(err) = result.unwrap_or_else(|err| Err(err.into())) {
                            app.chat_widget.add_error_message(format!("Could not restart the background server: {err:#}"));
                        }
                        AppRunControl::Continue
                    }
                    Some((backend, valid)) = discovery(
                        &mut cloud_discovery, &mut candidate, &mut cloud_login, check_cloud_login,
                    ) => {
                        let (client, config) = *backend;
                        if valid {
                            app.register_discovered_cloud(&mut backends, discovered_cloud_id, client, config);
                        } else {
                            tokio::spawn(client.shutdown());
                        }
                        AppRunControl::Continue
                    }
                    Some((handle, mut environments, source)) = task(&mut cloud_environment_picker) => {
                        let current = codex_app_server_client::CloudRequestHandle::model_catalog_is_current(&handle);
                        if !current && Result::is_ok(&environments) {
                            environments = Err("Cloud environment catalog is unavailable".into());
                        }
                        let view = super::cloud_environments::cloud_environment_picker(environments, source);
                        app.chat_widget.replace_selection_view_if_present(
                            super::cloud_environments::LOADING_VIEW_ID, view,
                        );
                        AppRunControl::Continue
                    }
                    Some(event) = mailbox(&mut app.saved_openings, &mut app_event_rx, has_deferred_view_events) => {
                        // Pop only after this branch wins; older accepted work precedes the mailbox.
                        let Some(event) = app.pop_deferred_view_event().or(event) else { continue };
                        let Some(event) = app.accept_backend_completion(event) else { continue };
                        let Some(event) = app.route_thread_view_event(tui, backends.session_at(displayed_session), event) else { continue };
                        if matches!(&event, AppEvent::RemoteControl(_) | AppEvent::RemoteControlForBackend { .. } | AppEvent::RemoteControlFinished { .. }) {
                            super::remote_control::handle(&mut app, &backends, event);
                            if app.chat_widget.has_active_modal()
                                && let Err(err) = app.render_startup_frame(tui, &app_event_rx)
                            {
                                break Err(err);
                            }
                            continue;
                        }
                        let switch_backend = match &event {
                            AppEvent::ChooseCloudEnvironment => {
                                if let Some(source) = cloud_draft
                                    && app.chat_widget.no_modal_or_popup_active()
                                    && let AppServerRequestHandle::Cloud(handle) = backends.session_at(displayed_session).request_handle()
                                {
                                    app.chat_widget.show_selection_view(super::cloud_environments::loading_view());
                                    cloud_environment_picker = Some(Task::spawn(async move {
                                        let environments = handle.list_saved_environments().await.map_err(|error| error.to_string());
                                        (handle, environments, displayed_owner.thread(source))
                                    }));
                                }
                                continue;
                            }
                            AppEvent::StartCloudConversation { source, saved_environment }
                                if cloud_draft.map(|id| displayed_owner.thread(id)) == Some(*source) =>
                            {
                                Some((
                                    source.backend_id,
                                    NewBackendSession::ChangeCloudEnvironment {
                                        source: *source,
                                        environment: saved_environment.clone(),
                                    },
                                ))
                            }
                            AppEvent::StartCloudConversation { .. } => continue,
                            AppEvent::ChooseNewSessionCheckout { name } | AppEvent::NewSession { name }
                                if multi_backend => app.other_new_session_backend(&backends).await
                                    .map(|owner| (owner, NewBackendSession::Fresh { name: name.clone() })),
                            AppEvent::CycleNewConversationBackend => {
                                let Some(owner) = next_backend else { continue };
                                Some((owner, NewBackendSession::CarryDraft))
                            }
                            _ => None,
                        };
                        if let Some((owner, session)) = switch_backend {
                            if let Err(message) = Box::pin(app.start_new_session_on_other_backend(tui, &mut backends, owner, session)).await {
                                app.chat_widget.add_error_message(message);
                            }
                            continue;
                        }
                        if let AppEvent::FocusCloudTask(target) = event {
                            let result = crate::boxed_future!(app.focus_cloud(tui, &mut backends, &target, verify)).await;
                            app.chat_widget.resume_task_input();
                            let Err(AppRunControl::Exit(reason)) = result else { continue };
                            break Ok(reason);
                        }
                        if let AppEvent::ResumeBackendSession(target) = event {
                            let thread_id = target.thread_id;
                            let result = app.resume_backend_session(tui, &mut backends, target).await;
                            if app.finish_docked_task_opening(tui, thread_id)
                                && app.chat_widget.has_active_modal()
                                && let Err(err) = app.render_startup_frame(tui, &app_event_rx)
                            {
                                break Err(err);
                            }
                            match result {
                                Ok(AppRunControl::Continue) => continue,
                                Ok(AppRunControl::Exit(reason)) => break Ok(reason),
                                Err(error) => break Err(error),
                            }
                        }
                        let is_initial_session_header = matches!(
                            &event,
                            AppEvent::InsertHistoryCell(cell)
                                if cell.as_any().is::<history_cell::SessionInfoCell>()
                        );
                        let event_session = match &event {
                            // Account-wide reports use the local server even while viewing a Cloud thread.
                            AppEvent::OpenAnalytics { .. } => local_session.unwrap_or(displayed_session),
                            AppEvent::RunAgentsOverviewAction { thread_id, action: AgentsOverviewAction::Archive } => {
                                match app.overview_archive_session(&backends, *thread_id).await {
                                    Ok(slot) => slot,
                                    Err(message) => {
                                        app.add_agents_overview_error(message.into());
                                        tui.frame_requester().schedule_frame();
                                        continue;
                                    }
                                }
                            }
                            AppEvent::SideCreated { backend_id, .. } if *backend_id != displayed_owner => {
                                parked_side_completions.entry(*backend_id).or_default().push(event);
                                continue;
                            }
                            AppEvent::DynamicToolThreadStarted { backend_id: Some(backend_id), .. }
                            | AppEvent::DynamicToolResumeFailed { backend_id: Some(backend_id), .. }
                            | AppEvent::ResolveCloudTaskRead { caller: crate::backend_id::ThreadKey { backend_id, .. }, .. }
                            | AppEvent::TaskToolsAvailable { backend_id, .. }
                            | AppEvent::OlderThreadHistoryLoaded { key: crate::backend_id::ThreadKey { backend_id, .. }, .. }
                            | AppEvent::UserVerificationFinished { backend_id, .. }
                            | AppEvent::ThreadTitleStarted { backend_id, .. }
                            | AppEvent::GeneratedThreadTitle { backend_id, .. }
                            | AppEvent::RecapStarted { backend_id, .. }
                            | AppEvent::RecapGenerated { backend_id, .. }
                            | AppEvent::SavedSideChatsLoaded { backend_id, .. }
                            | AppEvent::SidebarDocumentResolved { backend_id, .. }
                            | AppEvent::SidebarDocumentLoaded { backend_id, .. }
                            | AppEvent::SidebarFilesLoaded { backend_id, .. }
                            | AppEvent::SideChatArchived { backend_id, .. }
                            | AppEvent::StartupThreadStarted { backend_id, .. } => {
                                let Some(slot) = backends.slot(*backend_id) else { continue };
                                slot
                            }
                            _ => match app.voice_backend_for_event(&event) {
                                Some(owner) => {
                                    // A parked call's backend may have disconnected. Never send
                                    // its SDP, speech, or hangup through the displayed backend.
                                    let Some(session) = backends.slot(owner) else {
                                        continue;
                                    };
                                    session
                                }
                                None => displayed_session,
                            },
                        };
                        // A modal deferred behind a snapshot reset still needs its first frame
                        // and protected-input drain when replay completes.
                        // The discard confirmation needs a first frame even over Command Center.
                        let confirm_exit = matches!(event, AppEvent::ExitFromReconnect);
                        let had_visible_modal = app.chat_widget.has_active_modal()
                            && !app.awaiting_side_replay(tui);
                        match Box::pin(app.handle_event(tui, backends.session_at_mut(event_session), event)).await {
                            Ok(AppRunControl::Continue) => {
                                if is_initial_session_header {
                                    waiting_for_initial_session_header = false;
                                }
                                if (!had_visible_modal || confirm_exit)
                                    && app.chat_widget.has_active_modal()
                                    && let Err(err) = app.render_startup_frame(tui, &app_event_rx)
                                {
                                    break Err(err);
                                }
                                AppRunControl::Continue
                            }
                            Ok(AppRunControl::Exit(reason)) => AppRunControl::Exit(reason),
                            Err(err) if app.recover_transport_error(&err) => AppRunControl::Continue,
                            Err(err) => break Err(err),
                        }
                    }
                    // Pop inside the selected branch so a competing draw or key
                    // never consumes a queued event.
                    () = ready(), if App::should_handle_active_thread_events(
                        waiting_for_initial_session_configured,
                        has_queued_thread_events
                    ) && !has_pending_app_events && !app.reconnect.offline => {
                        if let Some(event) = app.pop_active_thread_event()
                            && let Err(err) = app.handle_active_thread_event(tui, backends.session_at_mut(displayed_session), event).await
                        {
                            break Err(err);
                        }
                        AppRunControl::Continue
                    }
                    event = terminal(&mut tui_events, draw_only), if can_read_terminal
                        && (app.reconnect.offline || !block_terminal_input_for_pending_startup_events) => {
                        if let Some(crate::tui::TerminalInput::SelectMention) = event {
                            if app.overlay.is_none() {
                                app.chat_widget.complete_deferred_mention();
                            }
                            AppRunControl::Continue
                        } else if let Some(crate::tui::TerminalInput::Event(event)) = event {
                            if matches!(&event, TuiEvent::FocusGained) {
                                notice_poll_at = tokio::time::Instant::now();
                            }
                            let is_input = matches!(
                                &event,
                                TuiEvent::Key(key)
                                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                            ) || matches!(&event, TuiEvent::Paste(_));
                            if is_input {
                                offer_recap = false;
                                app.chat_widget.cancel_year_recap_check();
                            }
                            if is_input
                                && !app.reconnect.offline
                                && pending_startup_draft.is_none()
                                && !waiting_for_initial_session_configured
                                && app_event_rx.is_empty()
                                && !app.startup_pending_protected_request
                                && !app.chat_widget.has_pending_protected_request()
                                && !app.has_queued_thread_events()
                                && !app.startup_events.iter().any(|event| {
                                    matches!(event, ThreadBufferedEvent::Request(_))
                                })
                            {
                                app.startup_protected_input_boundary = false;
                            }
                            // Keep terminal dispatch off the stack shared with side-thread transitions.
                            match Box::pin(app.handle_tui_event(tui, backends.session_at_mut(displayed_session), event)).await {
                                Ok(control) => control,
                                Err(err) if app.recover_transport_error(&err) => AppRunControl::Continue,
                            Err(err) => break Err(err),
                            }
                        } else {
                            // Hangup is not an intentional quit. Leave the record
                            // for a terminal that is saving this pane at shutdown.
                            tui.terminal_resume = None;
                            tracing::warn!("terminal input stream closed; shutting down active thread");
                            app.handle_exit_mode(backends.session_at_mut(displayed_session), ExitMode::ShutdownFirst).await
                        }
                    }
                    // Some terminals deliver Ctrl+C as a signal instead of a key event.
                    Some(()) = ctrl_c(&mut ctrl_c) => {
                        let event = TuiEvent::Key(KeyEvent::new_with_kind(
                            KeyCode::Char('c'),
                            KeyModifiers::CONTROL,
                            KeyEventKind::Press,
                        ));
                        match Box::pin(app.handle_tui_event(tui, backends.session_at_mut(displayed_session), event)).await {
                            Ok(control) => control,
                            Err(err) if app.recover_transport_error(&err) => AppRunControl::Continue,
                            Err(err) => break Err(err),
                        }
                    }
                    update = backend(&mut backends, displayed_owner, paused_backend) => {
                        use super::backend_sessions::BackendUpdate;
                        let (owner, app_server_event) = match update {
                            BackendUpdate::Reconnected(owner, result) => {
                                if let Ok(connected) = result {
                                    app.finish_background_reconnect(&mut backends, owner, *connected).await;
                                    tui.frame_requester().schedule_frame();
                                }
                                continue;
                            }
                            BackendUpdate::Event(owner, event) => (owner, event),
                        };
                        match app_server_event {
                            Some(event) if app.defer_side_startup_notification(&event) => {
                                backends.defer_side_startup(event);
                            }
                            Some(event) if owner != displayed_owner || !app.reconnect.offline => {
                                if matches!(&event.event, codex_app_server_client::AppServerEvent::Disconnected { .. }) {
                                    app.backend_disconnected(&mut backends, owner);
                                }
                                if let Some(slot) = backends.slot(owner) {
                                    match event {
                                        crate::app_server_session::AppServerSessionEvent { event: codex_app_server_client::AppServerEvent::ServerRequest(request), .. }
                                            if owner != displayed_owner => {
                                            let session = backends.session_at(slot);
                                            let request = super::app_server_requests::BufferedServerRequest::new(*request, &session.request_handle());
                                            if let Some(settings) = backends.settings.get(&owner) {
                                                app.handle_server_request_event(session, request, Some(&settings.config)).await;
                                            } else {
                                                let _ = request.reply.reject(codex_app_server_protocol::JSONRPCErrorError {
                                                    code: -32000, message: "Source backend configuration unavailable".into(), data: None,
                                                }).await;
                                            }
                                        }
                                        event => {
                                            let session = backends.session_at(slot);
                                            app.handle_polled_backend_event(session, event).await;
                                        }
                                    }
                                }
                            }
                            Some(_) => {}
                            None => {
                                app.backend_disconnected(&mut backends, owner);
                                if owner == displayed_owner {
                                    if app.reconnect.offline && app.pending_startup_thread_start {
                                        reconnect = None;
                                    } else if !app.pending_startup_thread_start {
                                        app.begin_reconnect();
                                    }
                                }
                                tracing::warn!("app-server event stream closed");
                            }
                        }
                        AppRunControl::Continue
                    }
                    result = idle(&mut thread_view.chat_widget.pending_cloud_status), if !thread_view.chat_widget.thread_stream_disconnected && !has_pending_app_events => {
                        app.finish_cloud_idle_check(backends.session_at_mut(displayed_session), result).await;
                        AppRunControl::Continue
                    }
                    Some(result) = resume(&mut app.reconnect.cloud_resume), if !has_pending_app_events => {
                        let Some(attempt) = app.reconnect.cloud_resume.take() else { continue };
                        let outcome = result.unwrap_or_else(|error| Err(error.into()));
                        match Box::pin(app.finish_cloud_resume(
                            tui,
                            backends.session_at_mut(displayed_session),
                            attempt,
                            outcome,
                        )).await {
                            Ok(control) => control,
                            Err(err) => break Err(err),
                        }
                    }
                    Some(result) = task(&mut reconnect), if !has_pending_app_events => {
                        match result {
                            Ok(connected) => {
                                if let Err(err) = crate::boxed_future!(app.finish_reconnect(tui, backends.session_at_mut(displayed_session), &mut app_event_rx, connected, CODEX_CLI_VERSION)).await {
                                    break Err(err);
                                }
                                backends.resume_events(displayed_owner);
                                // Reconnect retains the backend ID, so rediscover notices on the new connection.
                                notice_fetch = Some(fetch_notice(backends.session_at(displayed_session)));
                                waiting_for_initial_session_configured = app.pending_startup_thread_start;
                                if app.pending_startup_thread_start {
                                    app.provider_fallback = None;
                                    let server = backends.session_at(displayed_session);
                                    let config = scoped.as_deref().unwrap_or(&app.config);
                                    launch_choices.persistent_available = server.persistent_available_for_new_chat(
                                        config,
                                        &launch_provider,
                                        launch_choices.model.as_deref(),
                                    );
                                    spawn_startup_thread_start(
                                        server,
                                        app.local_settings.clone(),
                                        config.clone(),
                                        launch_choices.clone(),
                                        app.app_event_tx.clone(),
                                        managed_worktree.clone(),
                                        app.backend_preference_context.clone(),
                                    );
                                }
                            }
                            Err(error) => {
                                if app.pending_startup_thread_start {
                                    app.pending_startup_thread_start = false;
                                    app.chat_widget.cancel_startup_submission();
                                    app.chat_widget
                                        .set_initial_user_message_submit_suppressed(
                                            /*suppressed*/ true,
                                        );
                                    if let Some(message) =
                                        app.chat_widget.initial_user_message.take()
                                    {
                                        app.chat_widget.restore_user_message_to_composer(message);
                                    }
                                }
                                app.reconnect_failed();
                                app.chat_widget.add_error_message(error.to_string());
                            }
                        }
                        AppRunControl::Continue
                    }
                    Some(_) = deadline(pending_resize.map(|(_, at)| at)) => {
                        if let Some((expected, _)) = pending_resize.take()
                        {
                            let actual = crate::terminal_size_telemetry::read_size();
                            if actual != expected {
                                pending_resize = Some((actual, Instant::now() + Duration::from_secs(/*secs*/ 15)));
                            } else {
                                let tags = crate::terminal_size_telemetry::tags(actual);
                                if tags != settled_size_tags {
                                    crate::terminal_size_telemetry::record(&app.terminal_size_tags, "resize", actual);
                                }
                                settled_size_tags = tags;
                            }
                        }
                        AppRunControl::Continue
                    }
                    Some(_) = deadline(rate_limit_poll_deadline), if backends.is_listening(displayed_owner) => {
                        app.refresh_rate_limits(backends.session_at(displayed_session), RateLimitRefreshOrigin::Periodic);
                        AppRunControl::Continue
                    }
                    Some(_) = tick(Some(&mut cloud_inventory_poll)), if cloud_owner.is_some() => {
                        if let Some(session) = cloud_owner.and_then(|owner| backends.session(owner))
                            && let AppServerRequestHandle::Cloud(handle) = session.request_handle()
                        {
                            app.poll_cloud_inventory(session, handle.has_attachment());
                        }
                        AppRunControl::Continue
                    }
                    Some(_) = deadline(title_refresh) => {
                        app.chat_widget.refresh_goal_status_indicator_for_time_tick();
                        app.chat_widget.refresh_terminal_title();
                        AppRunControl::Continue
                    }
                    Some(_) = tick(thread_view.commit_animation.as_mut()), if !has_pending_app_events => {
                        app.chat_widget.on_commit_tick();
                        AppRunControl::Continue
                    }
                };
                if App::should_stop_waiting_for_initial_session(
                    waiting_for_initial_session_configured,
                    app.root_thread_id(),
                ) {
                    waiting_for_initial_session_configured = false;
                    let had_active_modal = app.chat_widget.has_active_modal();
                    if let Err(err) = app.drain_active_thread_events(tui).await {
                        break Err(err);
                    }
                    if !had_active_modal
                        && app.chat_widget.has_active_modal()
                        && let Err(err) = app.render_startup_frame(tui, &app_event_rx)
                    {
                        break Err(err);
                    }
                }
                match control {
                    AppRunControl::Continue => {
                        if app.reconnect.offline && !app.pending_startup_thread_start {
                            pending_startup_submission = false;
                            app.chat_widget.cancel_startup_submission();
                        }
                        if app_event_rx.is_empty() && !app.has_queued_startup_protected_request() {
                            app.chat_widget.restore_startup_input_when_ready(
                                &mut pending_startup_draft,
                                &mut pending_startup_submission,
                            );
                        }
                        if offer_recap
                            && pending_startup_draft.is_none()
                            && !waiting_for_initial_session_configured
                            && app.root_thread_id().is_some()
                            && app.root_thread_id() == app.chat_widget.thread_id()
                            && app_event_rx.is_empty()
                            && !app.has_queued_startup_protected_request()
                        {
                            offer_recap = false;
                            app.chat_widget.check_year_recap();
                        }
                        if terminal_color_probe_pending
                            && app.ready_for_terminal_color_probe(!app_event_rx.is_empty())
                        {
                            app.probe_startup_colors(tui);
                            terminal_color_probe_pending = false;
                        }
                    }
                    AppRunControl::Exit(reason) => break Ok(reason),
                }
            }
        };
        if matches!(
            exit_reason_result,
            Ok(ExitReason::UserRequested | ExitReason::TurnInterrupted)
        ) && let Some(reporter) = &mut tui.terminal_resume
        {
            reporter.clear(&mut std::io::stdout());
        }
        // Let the pending terminal poll unwind while the app server shuts down.
        tui.pause_events();
        update_shutdown.cancel();
        app.chat_widget.cancel_image_paste();
        app.reconnect.cloud_resume = None;
        app.agents_overview.cloud_rows.reset();
        // Skip pending inference on exit. Give the fallback writes a bounded chance
        // to finish before closing the connections they use.
        if app.cloud_title_shutdown.send(()).is_ok()
            && tokio::time::timeout(Duration::from_secs(3), app.cloud_title_shutdown.closed())
                .await
                .is_err()
        {
            tracing::debug!("timed out waiting for pending background writes during shutdown");
        }
        for cancellation in app.threads.pending_thread_titles.values() {
            cancellation.cancel();
        }
        app.chat_widget.picker_usage_mut().flush().await;
        // Closing a remote or embedded connection can abandon an outstanding archive.
        let archive_warnings = app
            .finish_pending_archives(tokio::time::Instant::now() + Duration::from_secs(/*secs*/ 5))
            .await;
        if let Err(err) = backends.shutdown().await {
            tracing::warn!(error = %err, "failed to shut down embedded app server");
        }
        let clear_pet_result = tui.clear_ambient_pet_image();
        let clear_images = tui.terminal.clear_frame_images(&mut tui.retained_images);
        let clear_result = clear_images.and(tui.terminal.clear());
        if let Some(task) = app.daemon_restart.take()
            && let Err(err) = task.await.unwrap_or_else(|err| Err(err.into()))
        {
            tracing::warn!(error = %err, "failed to finish background server restart during exit");
        }
        // Background callbacks can retain event senders after the input loop exits.
        app.app_event_tx.pasted_images.clear();
        // Keep the alternate screen active until the outer guard restores both keyboard stacks.
        let exit_reason = match exit_reason_result {
            Ok(exit_reason) => {
                clear_pet_result?;
                clear_result?;
                exit_reason
            }
            Err(err) => {
                if let Err(clear_pet_err) = clear_pet_result {
                    tracing::warn!(error = %clear_pet_err, "failed to clear ambient pet image");
                }
                if let Err(clear_err) = clear_result {
                    tracing::warn!(error = %clear_err, "failed to clear terminal UI");
                }
                if archive_warnings.is_empty() {
                    return Err(err);
                }
                return Err(err.wrap_err(archive_warnings.join("\n")));
            }
        };
        let mut info = app.exit_info(exit_reason).await;
        info.archive_warnings = archive_warnings;
        // Once raw mode is disabled, a second Ctrl+C becomes a console event.
        // Subscribe before that handoff and keep the listener through the final write.
        #[cfg(windows)]
        if info.update_action.is_none() {
            info.shutdown_ctrl_c = tokio::signal::windows::ctrl_c()
                .inspect_err(|err| tracing::warn!("failed to handle Ctrl+C during exit: {err}"))
                .ok()
                .map(Arc::new);
        }
        Ok(info)
    }
}
