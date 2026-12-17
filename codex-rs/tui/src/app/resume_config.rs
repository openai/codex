//! Folder-entry consent and configuration for command-center dispatch and resume.
//! Keeps CLI/runtime cwd precedence, remote-workspace checks, and interactive prompts aligned.
//! Stored-backend settings stay with the candidate; active-backend resume refreshes preferences.

use super::resume_preparation::ResumeSource;
use super::*;
use crate::onboarding::onboarding_screen::check_directory_trust;
use crate::startup_draft::StartupDraftPump;
use crate::startup_hooks_review::StartupHooksReviewOutcome;
use crate::startup_hooks_review::load_startup_hooks_review_entry;
use crate::startup_hooks_review::maybe_run_startup_hooks_review;
use codex_config::types::ResumeCwdMode;

/// Marks "Current directory" unavailable for remote sessions without a local cwd override.
pub(super) fn resume_current_directory_availability(
    app_server_target: &AppServerTarget,
    environment_manager: &EnvironmentManager,
    cwd_override: Option<&Path>,
) -> crate::config_panel::ResumeCurrentAvailability {
    if crate::uses_remote_workspace_or_environment(app_server_target, environment_manager)
        && cwd_override.is_none()
    {
        crate::config_panel::ResumeCurrentAvailability::RequiresCwdOverride
    } else {
        crate::config_panel::ResumeCurrentAvailability::Available
    }
}

impl App {
    // Keep the original chat responsive to approvals. Retry by ID through its editable
    // slash command queue so a rename cannot redirect the switch while the turn finishes.
    fn queue_interactive_resume(&mut self, thread_id: ThreadId) {
        self.chat_widget.queue_user_message_with_options(
            format!("/resume {thread_id}").into(),
            crate::bottom_pane::QueuedInputAction::ParseSlash,
            Vec::new(),
        );
    }

    pub(super) fn resume_cwd_context<'a>(
        &'a self,
        target: &AppServerTarget,
        local_settings: &crate::local_settings::LocalSettings,
        current_cwd: &'a Path,
        runtime_cwd: Option<&'a Path>,
        remote_cwd: Option<&'a Path>,
    ) -> Option<crate::session_resume::ResumeCwdContext<'a>> {
        let explicit_cwd = self.harness_overrides.cwd.as_deref().or(remote_cwd);
        let mode = crate::session_resume::effective_resume_cwd_mode(
            local_settings.tui.resume_cwd,
            explicit_cwd,
        );
        let allow_remember_current = explicit_cwd.is_some()
            || !crate::uses_remote_workspace_or_environment(target, &self.environment_manager);
        if !allow_remember_current
            && !matches!(target, AppServerTarget::Cloud)
            && matches!(mode, Some(ResumeCwdMode::Current))
        {
            return None;
        }
        Some(crate::session_resume::ResumeCwdContext {
            current_cwd,
            remembered_current_cwd: runtime_cwd.or(explicit_cwd).unwrap_or(&self.launch_cwd),
            allow_remember_current,
            mode,
        })
    }

    pub(super) async fn resume_config_for_target(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        target_session: &SessionTarget,
        source: ResumeSource<'_>,
    ) -> std::result::Result<(Config, crate::local_settings::LocalSettings), AppRunControl> {
        if let Err(error) = target_session.ensure_backend(app_server.backend_id()) {
            self.add_session_picker_error(error.to_string());
            return Err(AppRunControl::Continue);
        }
        // Active-backend resume keeps its existing eager settings refresh. A stored backend must
        // not replace the displayed conversation's settings before attachment succeeds.
        let (target, current_config, local_settings) = match source {
            ResumeSource::Active | ResumeSource::DuringTurn => {
                self.refresh_in_memory_config_from_disk_best_effort("resuming a thread")
                    .await;
                (
                    self.app_server_target.clone(),
                    self.config.clone(),
                    self.local_settings.clone(),
                )
            }
            ResumeSource::Backend(settings) => {
                let refreshed = async {
                    let config = self
                        .rebuild_config_for_cwd_from(
                            &settings.config,
                            &settings.local_settings,
                            &settings.target,
                            settings.config.cwd.to_path_buf(),
                        )
                        .await?;
                    let local_settings = settings
                        .local_settings
                        .reloaded(&config.config_layer_stack)?;
                    Ok::<_, color_eyre::Report>((config, local_settings))
                }
                .await;
                let (config, local_settings) = match refreshed {
                    Ok(refreshed) => refreshed,
                    Err(error) => {
                        tracing::warn!(%error, "failed to refresh resume settings; using stored backend configuration");
                        (settings.config.clone(), settings.local_settings.clone())
                    }
                };
                (settings.target.clone(), config, local_settings)
            }
        };
        let runtime = source.runtime_overrides(self);
        let remote_cwd = app_server.remote_cwd_override().map(Path::to_path_buf);
        let current_cwd = current_config.cwd.as_path();
        let Some(cwd) = self.resume_cwd_context(
            &target,
            &local_settings,
            current_cwd,
            runtime.working_directory.as_deref(),
            remote_cwd.as_deref(),
        ) else {
            self.add_session_picker_error(
                "`tui.resume_cwd = \"current\"` requires `--cd` when using a remote workspace"
                    .to_string(),
            );
            return Err(AppRunControl::Continue);
        };
        if matches!(target, AppServerTarget::Remote { .. })
            && let Some(requested) = self
                .harness_overrides
                .cwd
                .as_deref()
                .or(remote_cwd.as_deref())
        {
            let requested = crate::config_update::resolve_remote_cwd(
                &app_server.request_handle(),
                requested.to_string_lossy().into_owned(),
            )
            .await
            .ok()
            .map(crate::config_update::directory_spelling);
            let saved = app_server
                .thread_read(target_session.thread_id, /*include_turns*/ false)
                .await
                .ok()
                .and_then(|thread| {
                    crate::app_server_session::decode_thread_cwd(
                        &thread.cwd,
                        app_server.path_convention(),
                    )
                    .ok()
                })
                .map(crate::config_update::directory_spelling);
            if requested.is_none() || requested != saved {
                self.add_session_picker_error(
                    "Cannot verify saved permissions when resuming in a different remote directory."
                        .to_string(),
                );
                return Err(AppRunControl::Continue);
            }
        }
        let defer_resume =
            matches!(source, ResumeSource::DuringTurn).then_some(target_session.thread_id);
        let resume_cwd = if target.uses_remote_workspace() {
            current_cwd.to_path_buf()
        } else {
            let history_cwd = if matches!(cwd.mode, Some(ResumeCwdMode::Current)) {
                None
            } else {
                crate::session_resume::read_session_cwd(app_server, target_session.thread_id)
                    .await
                    .or_else(|| target_session.cwd.clone())
            };
            if let Some(id) = defer_resume
                && cwd.needs_prompt(history_cwd.as_deref())
            {
                self.queue_interactive_resume(id);
                return Err(AppRunControl::Continue);
            }
            let outcome = crate::session_resume::resolve_cwd_for_resume_or_fork(
                tui,
                &local_settings,
                history_cwd,
                CwdPromptAction::Resume,
                cwd,
            )
            .await;
            match outcome {
                Err(err) => {
                    self.add_session_picker_error(format!(
                        "Failed to determine working directory for resume: {err}"
                    ));
                    return Err(AppRunControl::Continue);
                }
                Ok(crate::session_resume::ResolveCwdOutcome::Continue(Some(cwd)))
                | Ok(crate::session_resume::ResolveCwdOutcome::ContinueAfterPrompt(cwd)) => cwd,
                Ok(crate::session_resume::ResolveCwdOutcome::Continue(None)) => {
                    current_cwd.to_path_buf()
                }
                Ok(crate::session_resume::ResolveCwdOutcome::Exit) => {
                    self.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
                    return Err(AppRunControl::Continue);
                }
            }
        };

        let mut resume_config = match self
            .rebuild_config_for_resume_or_fallback(
                resume_cwd,
                (&current_config, &local_settings),
                &target,
            )
            .await
        {
            Ok(cfg) => cfg,
            Err(err) => {
                self.add_session_picker_error(format!(
                    "Failed to rebuild configuration for resume: {err}"
                ));
                return Err(AppRunControl::Continue);
            }
        };
        let resumed_thread = if matches!(target, AppServerTarget::LocalDaemon { .. }) {
            Some(
                self.wait_for_opening_task(
                    tui,
                    app_server.thread_read(target_session.thread_id, /*include_turns*/ false),
                )
                .await
                .map_err(|error| {
                    self.add_session_picker_error(format!(
                        "Unable to check resumed folder: {error}"
                    ));
                    AppRunControl::Continue
                })?,
            )
        } else {
            None
        };
        let trust_cwd = resume_config.0.cwd.to_path_buf();
        if let Some(local_settings) = self
            .confirm_directory_trust_for_target(
                tui,
                app_server,
                &target,
                &local_settings,
                &mut resume_config.0,
                &trust_cwd,
                crate::onboarding::DirectoryTrustOptions {
                    resumed_thread: resumed_thread.as_ref(),
                    defer_resume,
                    ..Default::default()
                },
                /*startup_draft*/ None,
            )
            .await?
        {
            resume_config.1 = local_settings;
        }
        Ok(resume_config)
    }

    pub(super) async fn confirm_directory_trust(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        config: &mut Config,
        cwd: &Path,
        options: crate::onboarding::DirectoryTrustOptions<'_>,
        startup_draft: Option<&mut StartupDraftPump>,
    ) -> std::result::Result<Option<crate::local_settings::LocalSettings>, AppRunControl> {
        let target = self.app_server_target.clone();
        let local_settings = self.local_settings.clone();
        self.confirm_directory_trust_for_target(
            tui,
            app_server,
            &target,
            &local_settings,
            config,
            cwd,
            options,
            startup_draft,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The destination target is explicit alongside the existing trust interaction inputs."
    )]
    pub(super) async fn confirm_directory_trust_for_target(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        target: &AppServerTarget,
        local_settings: &crate::local_settings::LocalSettings,
        config: &mut Config,
        cwd: &Path,
        options: crate::onboarding::DirectoryTrustOptions<'_>,
        mut startup_draft: Option<&mut StartupDraftPump>,
    ) -> std::result::Result<Option<crate::local_settings::LocalSettings>, AppRunControl> {
        // Keep the existing explicit remote --cd gate, including retries after cancellation.
        // Other remote destinations await authoritative trust-root metadata.
        let cwd = if target.uses_remote_workspace() {
            let Some(cwd) = app_server.remote_cwd_override() else {
                return Ok(None);
            };
            cwd
        } else {
            cwd
        };
        let result = check_directory_trust(
            tui,
            app_server,
            config,
            target,
            cwd,
            options,
            startup_draft.as_deref_mut(),
        )
        .await
        .map_err(|error| {
            self.add_session_picker_error(format!("Unable to check folder trust: {error}"));
            AppRunControl::Continue
        })?;
        if result.should_exit {
            if let Some(id) = options.defer_resume {
                self.queue_interactive_resume(id);
                return Err(AppRunControl::Continue);
            }
            if options.cancel == Some(crate::onboarding::TrustCancelAction::CurrentTask) {
                return Err(AppRunControl::Continue);
            }
            if self.overview_selected_index().is_none() {
                self.open_agents_overview(app_server);
            }
            return Err(AppRunControl::Continue);
        }
        if !app_server.uses_remote_workspace()
            && (result.directory_trust_persisted
                || options.cancel == Some(crate::onboarding::TrustCancelAction::CurrentTask))
        {
            *config = StartupDraftPump::run_with_optional_draft(
                startup_draft.as_deref_mut(),
                tui,
                self.rebuild_config_for_cwd_from(
                    config,
                    local_settings,
                    target,
                    config.cwd.to_path_buf(),
                ),
            )
            .await
            .map_err(|error| {
                self.add_session_picker_error(format!(
                    "Failed to reload trusted folder settings: {error}"
                ));
                AppRunControl::Continue
            })?;
            #[cfg(target_os = "windows")]
            if result.directory_trust_persisted && self.current_displayed_thread_id().is_none() {
                self.windows_sandbox.prompt_after_trust = true;
            }
            let local_settings = local_settings
                .reloaded(&config.config_layer_stack)
                .map_err(|error| {
                    self.add_session_picker_error(format!(
                        "Failed to reload trusted folder settings: {error}"
                    ));
                    AppRunControl::Continue
                })?;
            // Directory changes review hooks once, after attaching the destination.
            if result.directory_trust_persisted
                && options.resumed_thread.is_none()
                && options.cancel != Some(crate::onboarding::TrustCancelAction::CurrentTask)
            {
                let load_hooks = load_startup_hooks_review_entry(
                    app_server.request_handle(),
                    config.cwd.to_path_buf(),
                );
                let hooks = if let Some(draft) = startup_draft {
                    draft.apply_settings(&local_settings, config.cwd.as_path());
                    async {
                        let hooks = draft.run_until(tui, load_hooks).await?;
                        draft.flush_pending_events(tui).await?;
                        Ok::<_, std::io::Error>(hooks)
                    }
                    .await
                    .map_err(|error| {
                        self.add_session_picker_error(format!(
                            "Unable to load folder hooks: {error}"
                        ));
                        AppRunControl::Continue
                    })?
                } else {
                    load_hooks.await
                };
                match maybe_run_startup_hooks_review(
                    app_server,
                    tui,
                    &local_settings,
                    config.bypass_hook_trust,
                    hooks,
                )
                .await
                .map_err(|error| {
                    self.add_session_picker_error(format!(
                        "Unable to review folder hooks: {error}"
                    ));
                    AppRunControl::Continue
                })? {
                    StartupHooksReviewOutcome::Continue => {}
                    StartupHooksReviewOutcome::OpenHooksBrowser(hooks) => {
                        self.chat_widget.open_hooks_browser(hooks);
                        return Err(AppRunControl::Continue);
                    }
                }
            }
            return Ok(Some(local_settings));
        }
        Ok(None)
    }
}
