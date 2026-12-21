//! Local directory transitions and managed worktrees with fresh or preserved conversation history.
//! Managed transitions and widget attachment run separately at the top of the event loop.

use super::managed_worktree_creation::check_background_terminals;
use super::session_lifecycle::ThreadAttachPresentation;
use super::*;
use crate::app_event::ManagedWorktreeTransition;
use crate::app_server_session::StartupLaunchChoices;
use crate::history_cell::McpInventoryLoadingCell as LoadingCell;
use crate::terminal_visualization_instructions::with_terminal_visualization_instructions;

enum DestinationConfig {
    Load,
    Prepared(Box<Config>),
}

/// Session and configuration prepared before the event loop attaches a managed checkout.
pub(super) struct ManagedWorktreeAttach {
    started: AppServerStartedThread,
    config: Box<Config>,
    local_settings: crate::local_settings::LocalSettings,
    keymap: RuntimeKeymap,
    cwd: AbsolutePathBuf,
    name_error: Option<String>,
    selected_profile: Option<PermissionProfileSelection>,
    worktree_choices: Option<StartupLaunchChoices>,
}

/// A /cd request awaiting a fresh event-loop iteration.
pub(super) struct PendingWorkingDirectoryChange {
    pub(super) source_thread_id: ThreadId,
    pub(super) source_cwd: AbsolutePathBuf,
    pub(super) destination: AbsolutePathBuf,
}

impl App {
    pub(super) async fn finish_working_directory_change(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        pending: PendingWorkingDirectoryChange,
    ) {
        if self.root_thread_id() != Some(pending.source_thread_id)
            || self.config.cwd != pending.source_cwd
            || !self
                .chat_widget
                .can_change_working_directory(pending.source_thread_id)
        {
            return self.working_directory_error(
                "Changing directories requires an idle primary session without queued input.",
            );
        }
        if crate::uses_remote_workspace_or_environment(
            &self.app_server_target,
            self.environment_manager.as_ref(),
        ) {
            return self.working_directory_error(
                "Changing directories is not supported for remote workspaces or remote execution environments.",
            );
        }
        self.change_working_directory(tui, app_server, pending.destination)
            .await;
    }

    pub(super) fn working_directory_error(&mut self, message: impl Into<String>) {
        self.chat_widget.add_error_message(message.into());
    }

    pub(super) async fn switch_to_managed_worktree(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        transition: ManagedWorktreeTransition,
    ) -> Result<()> {
        let source_thread_id = transition.source_thread_id;
        let source_cwd = &transition.source_cwd;
        let checkout = &transition.checkout;
        let mode = transition.mode;
        if self.reconnect.offline
            || (mode == crate::app_event::ManagedWorktreeMode::Fork
                && self.chat_widget.has_misalignment_policy_violation())
        {
            self.chat_widget.add_error_message(format!(
                "Cannot continue into the new worktree while the session is offline or blocked by a policy warning. An unused checkout was created at {}; remove it with `git worktree remove <checkout-path>` from the source repository.",
                checkout.root.display()
            ));
            return Ok(());
        }
        if self.root_thread_id() != Some(source_thread_id)
            || self.chat_widget.config_ref().cwd.as_path() != source_cwd.as_path()
            || !self
                .chat_widget
                .can_change_working_directory(source_thread_id)
        {
            self.chat_widget.add_error_message(format!(
                "The source conversation changed while creating the worktree. An unused checkout was created at {}; remove it with `git worktree remove <checkout-path>` from the source repository.",
                checkout.root.display()
            ));
            return Ok(());
        }
        let ManagedWorktreeTransition {
            manager,
            checkout,
            config,
            mode,
            name,
            ..
        } = transition;
        let checkout_root = checkout.root.clone();
        let cwd = AbsolutePathBuf::from_absolute_path(checkout.cwd.clone())
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
        self.change_working_directory_with_managed(
            tui,
            app_server,
            cwd,
            Some((manager, checkout, mode, name)),
            DestinationConfig::Prepared(config),
        )
        .await;
        if self.pending_managed_worktree_attach.is_none() {
            return Err(color_eyre::eyre::eyre!(
                "Could not start a session in the managed worktree. A checkout was retained at {}; remove it with `git worktree remove <checkout-path>` from the source repository if it is no longer needed.",
                checkout_root.display()
            ));
        }
        Ok(())
    }

    pub(super) async fn change_working_directory(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: AbsolutePathBuf,
    ) {
        self.change_working_directory_with_managed(
            tui,
            app_server,
            cwd,
            /*managed_worktree*/ None,
            DestinationConfig::Load,
        )
        .await;
    }

    async fn change_working_directory_with_managed(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        cwd: AbsolutePathBuf,
        managed_worktree: Option<(
            codex_worktree::WorktreeManager,
            codex_worktree::ManagedWorktree,
            crate::app_event::ManagedWorktreeMode,
            Option<String>,
        )>,
        destination_config: DestinationConfig,
    ) {
        if self.config.ephemeral || !cwd.as_path().is_dir() {
            return self.working_directory_error("This task cannot be safely replaced.");
        }
        let Some(thread_id) = self.chat_widget.thread_id() else {
            return;
        };
        if self
            .threads
            .pending_server_profiles
            .contains_key(&thread_id)
        {
            return self.working_directory_error(
                "Wait for permissions to update before changing directories.",
            );
        }
        if self.app_server_target.thread_params_mode()
            == crate::app_server_session::ThreadParamsMode::Remote
            && self
                .chat_widget
                .config_ref()
                .permissions
                .active_permission_profile()
                .is_some_and(|profile| !profile.id.starts_with(':'))
        {
            return self.working_directory_error(
                "Changing directories with a named profile is not supported.",
            );
        }
        let selected_profile = self
            .threads
            .overview
            .requested_permission_profiles
            .get(&thread_id)
            .cloned();
        if selected_profile
            .as_ref()
            .is_some_and(|profile| !profile.profile_id.starts_with(':'))
        {
            return self.working_directory_error(
                "Changing directories with an unconfirmed named profile is not supported.",
            );
        }
        let cells = &self.transcript_cells;
        if cells.iter().any(|cell| cell.as_any().is::<LoadingCell>()) {
            return self.working_directory_error("MCP inventory is still loading.");
        }
        let agents = self.agents().ordered_threads();
        let closed_agents: HashSet<_> = agents
            .iter()
            .filter_map(|(id, agent)| agent.is_closed.then_some(*id))
            .collect();
        let active = self
            .threads
            .thread_event_channels
            .iter()
            .any(|(id, channel)| {
                *id != thread_id
                    && !closed_agents.contains(id)
                    && !channel
                        .store
                        .try_lock()
                        .is_ok_and(|store| store.active_turn_id().is_none())
            });
        if active || agents.iter().any(|(t, a)| *t != thread_id && a.is_running) {
            return self.working_directory_error("Cannot change: another agent is running.");
        }
        let open_agents: Vec<_> = agents
            .iter()
            .filter_map(|(id, agent)| (!agent.is_closed).then_some(*id))
            .collect();
        let is_new_worktree = matches!(
            managed_worktree.as_ref().map(|(_, _, mode, _)| mode),
            Some(crate::app_event::ManagedWorktreeMode::New)
        );
        let rollout = self.chat_widget.rollout_path();
        let mut has_rollout = rollout.as_deref().is_some_and(rollout_path_is_resumable);
        let named_source = self
            .chat_widget
            .config_ref()
            .permissions
            .active_permission_profile()
            .is_some_and(|p| !p.id.starts_with(':'));
        if has_rollout && !is_new_worktree && named_source {
            return self.working_directory_error(
                "Changing directories with a named profile is not supported.",
            );
        }
        let channels = &self.threads.thread_event_channels;
        if !has_rollout
            && !is_new_worktree
            && (!self.chat_widget.token_usage().is_zero()
                || channels.get(&thread_id).is_some_and(|channel| {
                    channel.store.try_lock().map_or(/*default*/ true, |store| {
                        !store.turns.is_empty()
                            || store.buffer.iter().any(|event| {
                                matches!(
                                    event,
                                    ThreadBufferedEvent::Notification(notification)
                                        if matches!(notification.as_ref(),
                                            ServerNotification::TurnStarted(_)
                                            | ServerNotification::TurnCompleted(_))
                                )
                            })
                    })
                }))
        {
            return self.working_directory_error("Conversation history is not saved.");
        }
        let mut ids: HashSet<_> = channels
            .keys()
            .copied()
            .filter(|id| !closed_agents.contains(id))
            .collect();
        ids.extend(open_agents);
        let mut tracked_ids: Vec<_> = std::iter::once(thread_id)
            .chain(ids.iter().copied().filter(|id| *id != thread_id))
            .collect();
        let mut config = match destination_config {
            DestinationConfig::Prepared(config) => *config,
            DestinationConfig::Load => match self.rebuild_config_for_cwd(cwd.to_path_buf()).await {
                Ok(config) => config,
                Err(err) => {
                    return self.working_directory_error(format!("Cannot load {cwd:?}: {err}"));
                }
            },
        };
        let refreshed = if config.active_project.trust_level.is_none() {
            if let Some(message) = check_background_terminals(
                app_server,
                &self.app_server_target,
                &self.config.features,
                thread_id,
                tracked_ids.iter().copied(),
            )
            .await
            {
                return self.working_directory_error(message);
            }
            match self
                .confirm_directory_trust(
                    tui,
                    app_server,
                    &mut config,
                    cwd.as_path(),
                    crate::onboarding::DirectoryTrustOptions {
                        cancel: Some(crate::onboarding::TrustCancelAction::CurrentTask),
                        ..Default::default()
                    },
                    /*startup_draft*/ None,
                )
                .await
            {
                Ok(settings) => settings,
                Err(_) => return,
            }
        } else {
            None
        };
        if let Some((_, checkout, crate::app_event::ManagedWorktreeMode::Fork, _)) =
            managed_worktree.as_ref()
            && with_terminal_visualization_instructions(
                &self.config,
                self.config.developer_instructions.clone(),
            ) != with_terminal_visualization_instructions(
                &config,
                config.developer_instructions.clone(),
            )
        {
            return self.working_directory_error(format!(
                "Cannot fork into this worktree because developer instructions differ. Start a new conversation instead. An unused checkout was created at {}; remove it with `git worktree remove <checkout-path>` from the source repository.",
                checkout.root.display()
            ));
        }
        if is_new_worktree && let Err(error) = self.ensure_provider_save_complete(app_server) {
            return self.working_directory_error(error.to_string());
        }
        let mut destination_defaults = None;
        if !has_rollout
            || is_new_worktree
            || (self.runtime_permission_profile_override.is_none()
                && self
                    .config
                    .permissions
                    .active_permission_profile()
                    .is_some_and(|profile| {
                        profile.id == codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE
                    }))
        {
            match crate::config_update::read_effective_config_if_supported(
                app_server.request_handle(),
                cwd.as_path(),
            )
            .await
            {
                Ok(Some(defaults)) => {
                    if !is_new_worktree {
                        super::new_session::overlay_reasoning_summary(
                            &mut config,
                            &defaults.config,
                            &self.cli_kv_overrides,
                        );
                    }
                    crate::projectless::apply_defaults(
                        &mut config,
                        &self.harness_overrides,
                        app_server,
                        &self.environment_manager,
                        &defaults,
                    );
                    destination_defaults = Some(defaults);
                }
                Ok(None) => {}
                Err(error) => {
                    return self
                        .working_directory_error(format!("Cannot read defaults: {error:#}"));
                }
            }
        }
        let scope = if config.active_project.is_untrusted() {
            RuntimePolicyOverrideScope::ExplicitOnly
        } else {
            RuntimePolicyOverrideScope::All
        };
        let profile = self
            .runtime_permission_profile_override
            .as_ref()
            .filter(|_| selected_profile.is_none())
            .filter(|profile| {
                scope == RuntimePolicyOverrideScope::All
                    || profile.turn_override != RuntimePermissionProfileTurnOverride::Preserve
            })
            .cloned();
        if let Some(profile) = profile.as_ref()
            && (profile.turn_override == RuntimePermissionProfileTurnOverride::DirectoryGuard
                || profile
                    .active_permission_profile
                    .as_ref()
                    .is_some_and(|active| !active.id.starts_with(':')))
            && (!profile.matches_config(&config)
                || config.permissions.profile_workspace_roots()
                    != self.config.permissions.profile_workspace_roots())
        {
            return self.working_directory_error("Permission profile has different settings.");
        }
        if let Some(profile) = profile.as_ref()
            && profile.turn_override == RuntimePermissionProfileTurnOverride::Preserve
            && profile.active_permission_profile.is_none()
            && !crate::app_server_session::permission_profile_is_safely_represented_by_sandbox_mode(
                &profile.permission_profile,
                cwd.as_path(),
            )
        {
            return self.working_directory_error("Permission profile cannot be preserved by /cd.");
        }
        if selected_profile.is_none()
            && let Err(error) = self.apply_runtime_policy_overrides(&mut config, scope)
        {
            return self.working_directory_error(format!("{error:#}"));
        }
        let actual = config.permissions.approval_policy.value();
        let approval = self
            .runtime_approval_policy_override
            .filter(|_| selected_profile.is_none())
            .filter(|value| {
                scope == RuntimePolicyOverrideScope::All
                    || matches!(value, RuntimeApprovalPolicyOverride::Explicit(_))
            })
            .map(RuntimeApprovalPolicyOverride::policy);
        if approval.is_some_and(|p| actual != p.to_core())
            || profile.is_some_and(|profile| !profile.matches_config(&config))
        {
            return;
        }
        let local_settings = match refreshed {
            Some(settings) => settings,
            None => match self.local_settings.reloaded(&config.config_layer_stack) {
                Ok(settings) => settings,
                Err(error) => return self.chat_widget.add_error_message(error.to_string()),
            },
        };
        let keymap = match RuntimeKeymap::for_session(
            &local_settings.tui.keymap,
            local_settings.workspace_enabled(&config),
        ) {
            Ok(keymap) => keymap,
            Err(error) => return self.chat_widget.add_error_message(error),
        };
        let mut choices = StartupLaunchChoices::default();
        if !is_new_worktree {
            config.service_tier = self.chat_widget.configured_service_tier();
        } else if destination_defaults.is_some() {
            // Resolve the new checkout like /new before rechecking the source thread.
            choices = match self
                .new_session_execution(
                    &mut config,
                    app_server,
                    &local_settings,
                    destination_defaults.as_ref(),
                )
                .await
            {
                Ok(choices) => choices,
                Err(error) => return self.working_directory_error(error.to_string()),
            };
        } else {
            apply_managed_new_thread_defaults(
                &mut config,
                app_server.managed_new_thread_defaults(),
                &self.cli_kv_overrides,
                &self.harness_overrides,
            );
        }
        // Config reads and folder consent can overlap work from another client.
        if !self
            .backfill_loaded_subagent_threads(app_server)
            .await
            .completed
        {
            return self.working_directory_error("Cannot check agent status.");
        }
        ids.extend(
            self.agents()
                .ordered_threads()
                .iter()
                .filter_map(|(id, agent)| (!agent.is_closed).then_some(*id)),
        );
        tracked_ids = std::iter::once(thread_id)
            .chain(ids.iter().copied().filter(|id| *id != thread_id))
            .collect();
        for id in &tracked_ids {
            match app_server.thread_read(*id, /*include_turns*/ false).await {
                Ok(thread)
                    if matches!(
                        thread.status,
                        codex_app_server_protocol::ThreadStatus::Active { .. }
                    ) =>
                {
                    return self.working_directory_error("Cannot change: a task is running.");
                }
                Ok(_) => {}
                Err(error) => {
                    return self
                        .working_directory_error(format!("Cannot check task status: {error}"));
                }
            }
        }
        if let Some(message) = check_background_terminals(
            app_server,
            &self.app_server_target,
            &self.config.features,
            thread_id,
            tracked_ids,
        )
        .await
        {
            return self.working_directory_error(message);
        }
        has_rollout |= rollout.as_deref().is_some_and(rollout_path_is_resumable);
        let preserve_history = has_rollout && !is_new_worktree;
        // A saved fork must retain restrictions. A fresh replacement uses destination defaults.
        let source = self
            .chat_widget
            .confirmed_permissions
            .as_ref()
            .filter(|p| preserve_history && (selected_profile.is_none() || p.block_directory_fork))
            .cloned();
        if preserve_history && named_source {
            return self.working_directory_error(
                "Changing directories with a named profile is not supported.",
            );
        }
        if let Some(parent) = &source {
            // The legacy sandbox reply cannot confirm individual read denials.
            let reviewer = self
                .runtime_approvals_reviewer_override
                .unwrap_or(parent.reviewer);
            // Keep the destination's stricter policy for an untrusted project.
            let policy_rejected = approval.is_none()
                && !config.active_project.is_untrusted()
                && config
                    .permissions
                    .approval_policy
                    .set(parent.policy.to_core())
                    .is_err();
            let restrictions = self
                .chat_widget
                .config_ref()
                .permissions
                .permission_profile();
            let requirements = config.config_layer_stack.requirements();
            if policy_rejected
                || parent.block_directory_fork
                || restrictions
                    .file_system_sandbox_policy()
                    .has_denied_read_restrictions()
                || requirements.approvals_reviewer.can_set(&reviewer).is_err()
            {
                return self
                    .working_directory_error("Permission profile cannot be preserved by /cd.");
            }
            config.approvals_reviewer = reviewer;
        }
        let read_only = ActivePermissionProfile::read_only();
        let inherited_profile = source
            .as_ref()
            .filter(|p| {
                config.permissions.permission_profile() != &PermissionProfile::read_only()
                    && (p.active.as_ref() == Some(&read_only)
                        || p.profile.file_system_sandbox_policy()
                            == PermissionProfile::read_only().file_system_sandbox_policy())
            })
            .map(|_| PermissionProfileSelection {
                display_label: read_only.id.clone(),
                profile_id: read_only.id,
                approval_policy: Some(config.permissions.approval_policy.value().into()),
                approvals_reviewer: Some(config.approvals_reviewer),
            });
        if inherited_profile.is_some()
            && config
                .permissions
                .active_permission_profile()
                .is_some_and(|p| !p.id.starts_with(':'))
        {
            return self.working_directory_error("Permission profile cannot be preserved by /cd.");
        }
        let fork_profile = selected_profile.as_ref().or(inherited_profile.as_ref());
        let transitioned = if preserve_history {
            app_server
                .fork_thread_for_directory_change(
                    &local_settings,
                    config.clone(),
                    thread_id,
                    fork_profile,
                )
                .await
        } else {
            if !is_new_worktree {
                let prefs = destination_defaults.as_ref();
                self.stage_new_model(
                    app_server,
                    &mut config,
                    &mut choices,
                    &local_settings,
                    prefs,
                );
                choices.persistent_available = prefs.is_some_and(|defaults| {
                    let provider = app_server.explicit_model_provider(&config);
                    app_server.persistent_available_for_new_chat(
                        &config,
                        provider
                            .as_deref()
                            .or(defaults.config.model_provider.as_deref())
                            .unwrap_or(codex_model_provider_info::OPENAI_PROVIDER_ID),
                        config.model.as_deref().or(defaults.config.model.as_deref()),
                    )
                });
            }
            choices.persistent_available &= self.chat_widget.persistent_mode_available()
                && !self.chat_widget.waiting_for_luna_reserve();
            app_server
                .start_thread_in_directory(
                    &local_settings,
                    &config,
                    selected_profile.as_ref(),
                    &self.harness_overrides.additional_writable_roots,
                    &choices,
                )
                .await
        };
        let mut transitioned = match self.accept_primary_session(app_server, transitioned).await {
            Ok(value) => value,
            Err(e) => return self.working_directory_error(format!("Failed to change: {e}")),
        };
        let session = &transitioned.session;
        let permissions_match = if let Some(selected) = fork_profile {
            session
                .active_permission_profile
                .as_ref()
                .is_some_and(|active| active.id == selected.profile_id)
                && selected
                    .approval_policy
                    .is_none_or(|policy| session.approval_policy == policy)
                && selected
                    .approvals_reviewer
                    .is_none_or(|reviewer| session.approvals_reviewer == reviewer)
        } else {
            session.approval_policy.to_core() == config.permissions.approval_policy.value()
                && session.approvals_reviewer == config.approvals_reviewer
                && session.active_permission_profile
                    == config.permissions.active_permission_profile()
        };
        if session.thread_id == thread_id
            || crate::session_resume::cwds_differ(&session.cwd.to_path_buf(), cwd.as_path())
            || session.runtime_workspace_roots
                != config
                    .workspace_roots
                    .iter()
                    .map(codex_utils_path_uri::PathUri::from_abs_path)
                    .collect::<Vec<_>>()
            || !permissions_match
            || source.is_some_and(|parent| {
                let Some(child) = &session.confirmed_permissions else {
                    return true;
                };
                let Ok(destination) = cwd.canonicalize() else {
                    return true;
                };
                let before = parent.profile.file_system_sandbox_policy();
                let after = child.profile.file_system_sandbox_policy();
                // Moving up can expose a nested repo's metadata even if both grants say workspace-write.
                let roots = before.get_writable_roots_with_cwd(&parent.cwd.to_path_buf());
                let exposes_metadata = roots.iter().any(|root| {
                    root.root.starts_with(&destination)
                        && root.protected_metadata_names.iter().any(|name| {
                            after.can_write_local_path_with_cwd(&root.root.join(name), &destination)
                        })
                });
                (child.profile.network_sandbox_policy().is_enabled()
                    && !parent.profile.network_sandbox_policy().is_enabled())
                    || (!before.has_full_disk_write_access()
                        && (after.has_full_disk_write_access()
                            || exposes_metadata
                            || after.entries.iter().any(|entry| {
                                entry.access.can_write() && !before.entries.contains(entry)
                            })))
            })
        {
            if session.thread_id != thread_id {
                let _ = app_server.thread_unsubscribe(session.thread_id).await;
                if preserve_history {
                    let _ = app_server.thread_archive(session.thread_id).await;
                }
            }
            return self.working_directory_error("Requested directory or permissions not applied.");
        }
        if let Some((manager, checkout, _, _)) = managed_worktree.as_ref()
            && let Err(error) =
                manager.bind_thread(&checkout.root, &transitioned.session.thread_id.to_string())
        {
            let replacement_id = transitioned.session.thread_id;
            let _ = app_server.thread_unsubscribe(replacement_id).await;
            if preserve_history {
                let _ = app_server.thread_archive(replacement_id).await;
            }
            return self.working_directory_error(format!(
                "Cannot register managed worktree ownership: {error}"
            ));
        }
        let name_error = if let Some(name) = managed_worktree
            .as_ref()
            .and_then(|(_, _, _, name)| name.as_ref())
        {
            match app_server
                .thread_set_name(transitioned.session.thread_id, name.clone())
                .await
            {
                Ok(()) => {
                    transitioned.session.thread_name = Some(name.clone());
                    None
                }
                Err(error) => Some(format!("Failed to name the worktree session: {error}")),
            }
        } else {
            None
        };
        if let Err(error) = app_server.thread_unsubscribe(thread_id).await {
            let replacement_id = transitioned.session.thread_id;
            let _ = app_server.thread_unsubscribe(replacement_id).await;
            if preserve_history {
                let _ = app_server.thread_archive(replacement_id).await;
            }
            return self.working_directory_error(format!("Cannot change directories: {error}"));
        }
        for tracked_id in ids.into_iter().filter(|id| *id != thread_id) {
            if let Err(error) = app_server.thread_unsubscribe(tracked_id).await {
                tracing::warn!("failed to unsubscribe tracked thread {tracked_id}: {error}");
            }
        }
        let attach = ManagedWorktreeAttach {
            started: transitioned,
            config: Box::new(config),
            local_settings,
            keymap,
            cwd,
            name_error,
            selected_profile,
            worktree_choices: is_new_worktree.then_some(choices),
        };
        if managed_worktree.is_some() {
            let id = attach.started.session.thread_id;
            self.threads.overview.established_tasks.insert(id);
            // Let the large synchronous ChatWidget constructor run on a fresh event-loop stack.
            // Keep the old config paired with the old widget until the continuation runs.
            self.startup_protected_input_boundary = true;
            self.pending_managed_worktree_attach = Some(Box::new(attach));
        } else {
            self.attach_working_directory(tui, app_server, attach).await;
        }
    }

    pub(super) async fn attach_working_directory(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        attach: ManagedWorktreeAttach,
    ) {
        let ManagedWorktreeAttach {
            started,
            config,
            local_settings,
            keymap,
            cwd,
            name_error,
            selected_profile,
            worktree_choices,
        } = attach;
        let discovery = worktree_choices.map(|choices| {
            (
                choices
                    .provider_fallback
                    .and_then(|fallback| fallback.confirmed(&started.session)),
                choices
                    .provider_warning
                    .and_then(|warning| warning.confirmed(&config, &started.session)),
            )
        });
        self.local_settings = local_settings;
        self.refresh_server_version_overview_notice(CODEX_CLI_VERSION);
        self.config = *config;
        self.file_search
            .update_search_dir(self.config.cwd.to_path_buf());
        let notify = &self.local_settings.tui.notification_settings;
        tui.set_notification_settings(notify.method, notify.condition);
        if let Err(error) = tui.clear_ambient_pet_image() {
            tracing::warn!(%error, "failed to clear ambient pet image");
        }
        let attach_widget = App::replace_chat_widget_with_app_server_thread;
        let (lineage, message) = (ThreadAttachPresentation::SessionLineage, None);
        if let Err(error) = attach_widget(self, tui, started, lineage, message).await {
            return self.working_directory_error(format!("Could not restore session: {error}"));
        }
        if let Some((fallback, warning)) = discovery {
            self.provider_fallback = fallback;
            self.finish_model_discovery(warning);
        }
        if selected_profile.is_some() {
            self.adopt_inherited_server_selection();
        }
        if matches!(
            self.runtime_approval_policy_override,
            Some(RuntimeApprovalPolicyOverride::Restored(_))
        ) {
            self.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Restored(
                self.config.permissions.approval_policy.value().into(),
            ));
        }
        if self
            .runtime_permission_profile_override
            .as_ref()
            .is_some_and(|profile| {
                profile.turn_override == RuntimePermissionProfileTurnOverride::Preserve
            })
        {
            self.runtime_permission_profile_override = Some(
                RuntimePermissionProfileOverride::from_restored_config(&self.config),
            );
        }
        if let Some(error) = name_error {
            self.chat_widget.add_error_message(error);
        }
        self.cancel_pending_key_chord();
        self.keymap = keymap;
        self.merge_startup_warnings(tui, &history_cell::StartupWarningsCell::default());
        self.restore_runtime_theme_from_config();
        if !app_server.uses_remote_workspace()
            && !crate::uses_remote_workspace_or_environment(
                &self.app_server_target,
                &self.environment_manager,
            )
        {
            self.backend_preference_context.local_cwd = Some(cwd.to_path_buf());
        }
        self.runtime_working_directory_override = Some(cwd.to_path_buf());
        if let Some(message) = project_config_warning(&self.config) {
            self.chat_widget.add_warning_message(message);
        }
        let message = format!("Working directory changed to: {}", cwd.display());
        self.chat_widget.add_info_message(message, /*hint*/ None);
        self.review_folder_hooks_after_attach(app_server, cwd.to_path_buf())
            .await;
        tui.frame_requester().schedule_frame();
    }

    pub(super) async fn review_folder_hooks_after_attach(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
    ) {
        if !self.config.bypass_hook_trust {
            let load_review = crate::startup_hooks_review::load_startup_hooks_review_entry;
            let hooks = load_review(app_server.request_handle(), cwd).await;
            if hooks.hooks.iter().any(crate::hooks_rpc::hook_needs_review) {
                self.chat_widget.open_hooks_browser(hooks);
            }
        }
    }
}
