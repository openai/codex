//! Creates empty sessions from the command center without interrupting other agents.
//! Worktrees start at the repository default branch and bind only the new session.

use super::*;
use crate::app_server_session::is_server_shutting_down_error;
use crate::startup_draft::StartupDraftInitialScreen;
use crate::startup_draft::StartupDraftPump;
use crate::startup_draft::StartupDraftSessionAction;

/// Owns a freshly created checkout until the UI accepts its completion event.
/// Dropping a cancelled worker or undelivered event removes only a clean checkout.
#[derive(Debug)]
pub(crate) struct PendingWorktree {
    pub(in crate::app) manager: codex_worktree::WorktreeManager,
    pub(in crate::app) checkout: Option<codex_worktree::ManagedWorktree>,
}

impl Drop for PendingWorktree {
    fn drop(&mut self) {
        if let Some(checkout) = &self.checkout {
            let result = dunce::canonicalize(&checkout.root)
                .map_err(anyhow::Error::from)
                .and_then(|root| self.manager.remove(&checkout.source_root, &root));
            if let Err(error) = result {
                tracing::error!(path = %checkout.root.display(), %error, "Could not remove unclaimed worktree");
            }
        }
    }
}

impl App {
    fn agents_overview_retained_worktree_error(
        &mut self,
        checkout: &codex_worktree::ManagedWorktree,
        title: Option<&'static str>,
        reason: impl std::fmt::Display,
    ) {
        self.show_agents_overview_error(title, format!("{reason} A checkout was retained at {}; remove it with `git worktree remove <checkout-path>` from the source repository if it is no longer needed.", checkout.root.display()));
    }

    pub(in crate::app) async fn new_agents_overview_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: Option<PathBuf>,
    ) -> Result<AppRunControl> {
        if self.reconnect.offline || self.windows_sandbox_blocks_thread_switch() {
            return Ok(AppRunControl::Continue);
        }
        let previous_thread = self.current_displayed_thread_id();
        let mut draft = self
            .agents_overview
            .new_session_draft
            .take()
            .unwrap_or_else(|| {
                Box::new(StartupDraftPump::new(
                    tui,
                    StartupDraftInitialScreen::Composer,
                    StartupDraftSessionAction::NewWhileRunning,
                ))
            });
        draft.command_center = self.draft_command_center(tui, /*name*/ None);
        draft.apply_settings(
            &self.local_settings,
            cwd.as_deref()
                .unwrap_or(&self.chat_widget.session_cwd().to_path_buf()),
        );
        draft.show(tui)?;
        // Keep the large session-start future off the TUI's stack in dev builds.
        let result = Box::pin(self.start_agents_overview_session(
            tui,
            app_server,
            cwd,
            /*managed_worktree*/ None,
            Some(&mut draft),
        ))
        .await;
        if self.current_displayed_thread_id() != previous_thread {
            draft.flush_pending_paste_newline(tui).await?;
            self.chat_widget
                .empty_state_animation
                .borrow_mut()
                .continue_from(&mut draft.blossom.borrow_mut());
            self.chat_widget.restore_startup_draft(draft.take_draft());
        } else {
            // Retain edits if setup fails so retrying `n` does not lose the draft.
            if let Some(center) = &mut draft.command_center {
                center.cancel_start();
            }
            draft.flush_pending_events(tui).await?;
            draft.command_center = None;
            self.agents_overview.new_session_draft = Some(draft);
        }
        tui.frame_requester().schedule_frame();
        result
    }

    pub(in crate::app) async fn start_agents_overview_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: Option<PathBuf>,
        managed_worktree: Option<(
            codex_worktree::WorktreeManager,
            codex_worktree::ManagedWorktree,
        )>,
        mut startup_draft: Option<&mut StartupDraftPump>,
    ) -> Result<AppRunControl> {
        if self.reconnect.offline || self.windows_sandbox_blocks_thread_switch() {
            if let Some((_, checkout)) = &managed_worktree {
                self.agents_overview_retained_worktree_error(
                    checkout,
                    /*title*/ None,
                    "Could not start the session.",
                );
            }
            return Ok(AppRunControl::Continue);
        }
        self.cancel_cloud_inventory_refresh(app_server).await;
        // Keep folder consent and config loading off the session-start stack frame.
        let Some((config, local_settings, remote_cwd, choices)) = Box::pin(
            self.agents_overview_session_config(tui, app_server, cwd, startup_draft.as_deref_mut()),
        )
        .await
        else {
            if let Some((_, checkout)) = &managed_worktree {
                self.agents_overview_retained_worktree_error(
                    checkout,
                    /*title*/ None,
                    "Could not load the new session settings.",
                );
            }
            return Ok(AppRunControl::Continue);
        };
        let selected_profile = self.chat_widget.thread_id().and_then(|thread_id| {
            if let Some(selection) = self
                .threads
                .overview
                .requested_permission_profiles
                .get(&thread_id)
            {
                return Some(selection.clone());
            }
            let source = self.chat_widget.config_ref();
            let active = source.permissions.active_permission_profile()?;
            (self
                .threads
                .overview
                .selected_permission_profiles
                .get(&thread_id)
                == Some(&active.id))
            .then(|| PermissionProfileSelection {
                profile_id: active.id.clone(),
                approval_policy: Some(source.permissions.approval_policy.value().into()),
                approvals_reviewer: Some(source.approvals_reviewer),
                display_label: active.id,
            })
        });
        let saved_environment = StartupDraftPump::run_during_navigation(
            startup_draft.as_deref_mut(),
            tui,
            self.preferred_cloud_environment(&local_settings, app_server),
        )
        .await;
        // Destination consent can wait for input. Recheck the source just before thread/start.
        if let Some((_, checkout)) = &managed_worktree {
            let reason = match self
                .worktree_source_is_untrusted(&checkout.source_cwd)
                .await
            {
                Ok(false) => None,
                Ok(true) => Some(
                    "Cannot continue into the new worktree because source configuration changed."
                        .to_string(),
                ),
                Err(error) => Some(format!("{error:#}")),
            };
            if let Some(reason) = reason {
                self.agents_overview_retained_worktree_error(checkout, /*title*/ None, reason);
                return Ok(AppRunControl::Continue);
            }
        }
        let cloud_start = match &saved_environment {
            Some(environment) => {
                crate::app_server_session::CloudThreadStart::Saved(environment.id.clone())
            }
            None => crate::app_server_session::CloudThreadStart::Project(
                self.backend_preference_context.local_cwd.as_deref(),
            ),
        };
        let result = StartupDraftPump::run_with_optional_draft(
            startup_draft.as_deref_mut(),
            tui,
            Box::pin(app_server.start_thread_with_environment(
                crate::session_start::SessionStartConfig {
                    local_settings: &local_settings,
                    config: &config,
                },
                crate::app_server_session::ThreadStartChoices::Launch(&choices),
                /*session_start_source*/ None,
                remote_cwd.as_deref(),
                selected_profile.as_ref(),
                cloud_start,
            )),
        )
        .await;
        let result = match result {
            Ok((started, thread)) => self
                .accept_primary_session(app_server, Ok(started))
                .await
                .map(|started| (started, thread)),
            Err(error) => Err(error),
        };
        let (started, thread) = match result {
            Ok(started) => started,
            Err(error) => {
                let (title, message) = if matches!(
                    error.downcast_ref::<TypedRequestError>(),
                    Some(TypedRequestError::Server { source, .. })
                        if is_server_shutting_down_error(source)
                ) {
                    let mut message = String::from(
                        "New sessions are paused while active turns finish or are canceled. The default shutdown wait is up to one minute.",
                    );
                    if !matches!(self.app_server_target, AppServerTarget::Embedded) {
                        message.push_str(
                            " If the server restarts, Codex will reconnect automatically.",
                        );
                    }
                    (Some("Codex's background server is shutting down"), message)
                } else {
                    (None, format!("Failed to start session: {error}"))
                };
                if let Some((_, checkout)) = &managed_worktree {
                    self.agents_overview_retained_worktree_error(checkout, title, message);
                } else {
                    self.show_agents_overview_error(title, message);
                }
                return Ok(AppRunControl::Continue);
            }
        };
        let thread_id = started.session.thread_id;
        if let Some(selected) = selected_profile {
            self.threads
                .overview
                .selected_permission_profiles
                .insert(thread_id, selected.profile_id);
        }
        if let Some((manager, checkout)) = &managed_worktree {
            let result = if crate::session_resume::cwds_differ(
                &started.session.cwd.to_path_buf(),
                &checkout.cwd,
            ) {
                Err(anyhow::anyhow!(
                    "The server did not apply the worktree directory."
                ))
            } else {
                manager.bind_thread(&checkout.root, &thread_id.to_string())
            };
            if let Err(error) = result {
                let _ = app_server.thread_unsubscribe(thread_id).await;
                self.agents_overview_retained_worktree_error(checkout, /*title*/ None, error);
                return Ok(AppRunControl::Continue);
            }
        }
        self.threads
            .overview
            .blank_sessions
            .insert(thread_id, started.clone());
        // Use the dashboard's existing attachment path, which preserves running agents
        // and unsent input in the previous session. Do not send an initial turn.
        let control = Box::pin(self.attach_agents_overview_thread(
            tui,
            app_server,
            thread_id,
            Some(((config, local_settings), started)),
            startup_draft,
        ))
        .await?;
        if self.current_displayed_thread_id() == Some(thread_id)
            && let Some(environment) = saved_environment
        {
            self.threads
                .overview
                .draft_cloud_environments
                .insert(thread_id, (app_server.backend_id(), environment));
        }
        if self.current_displayed_thread_id() != Some(thread_id) {
            self.threads.overview.blank_sessions.remove(&thread_id);
            let _ = app_server.thread_unsubscribe(thread_id).await;
            if let Some((_, checkout)) = &managed_worktree {
                self.agents_overview_retained_worktree_error(
                    checkout,
                    /*title*/ None,
                    "Could not open the new session.",
                );
            }
        } else if self.agents_overview.workspace.is_open() {
            self.focus_workspace_composer(tui);
            self.show_started_task(thread_id, *thread);
        }
        Ok(control)
    }

    pub(in crate::app) async fn new_agents_overview_worktree(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: Option<AbsolutePathBuf>,
    ) {
        if self.reconnect.offline
            || self.pending_managed_worktree_creation
            || self.windows_sandbox_blocks_thread_switch()
        {
            return;
        }
        if crate::uses_remote_workspace_or_environment(
            &self.app_server_target,
            self.environment_manager.as_ref(),
        ) {
            self.add_agents_overview_error(
                "Managed worktrees require local worktree support.".to_string(),
            );
            return;
        }
        let Some((config, ..)) = self
            .agents_overview_session_config(
                tui,
                app_server,
                cwd.map(Into::into),
                /*startup_draft*/ None,
            )
            .await
        else {
            return;
        };
        let setup = async {
            anyhow::ensure!(
                !config.active_project.is_untrusted(),
                "The source project is not trusted."
            );
            let host = crate::legacy_core::config::load_config_toml_with_layer_stack(
                &self.config.codex_home,
                /*cwd*/ None,
                Vec::new(),
                codex_config::ConfigLoadOptions::default(),
            )
            .await?;
            let settings = codex_worktree::WorktreeSettings::for_cli(
                &self.config.codex_home,
                host.config_toml.desktop.as_ref(),
            )?;
            anyhow::Ok(codex_worktree::WorktreeManager::new(settings))
        }
        .await;
        let manager = match setup {
            Ok(value) => value,
            Err(error) => return self.add_agents_overview_error(error.to_string()),
        };
        self.pending_managed_worktree_creation = true;
        self.agents_overview
            .view_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .creating_worktree = true;
        let sender = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                codex_worktree::default_worktree_base(config.cwd.as_path())
                    .and_then(|base| {
                        manager.create(&codex_worktree::CreateWorktree {
                            source_cwd: config.cwd.to_path_buf(),
                            base: Some(base),
                        })
                    })
                    .map(|checkout| PendingWorktree {
                        manager,
                        // Recheck the same trust key as before Git canonicalized the source.
                        checkout: Some(codex_worktree::ManagedWorktree {
                            source_cwd: config.cwd.into_path_buf(),
                            ..checkout
                        }),
                    })
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap_or_else(|error| Err(format!("Worktree creation task failed: {error}")));
            sender.send(AppEvent::AgentsOverviewWorktreeCreated(result));
        });
    }
}
