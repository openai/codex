//! Prepare conversations through their owning backend before replacing the UI.

use super::agents_overview::BlankRelease;
use super::backend_sessions::BackendSessions;
use super::backend_sessions::SessionSlot;
use super::cloud_switch_wait::ClipboardHandoff;
use super::cloud_switch_wait::finish_cloud_handoff;
use super::cloud_switch_wait::finish_failed_cloud_switch;
use super::cloud_switch_wait::wait_for_cloud_switch;
use super::resume_preparation::ResumeSource;
use super::session_lifecycle::PreparedFreshSession;
use super::session_lifecycle::ThreadAttachPresentation;
use super::*;
use crate::backend_id::ThreadKey;
use crate::startup_draft::StartupDraftPump;
use futures::TryFutureExt;

pub(super) enum NewBackendSession {
    Fresh {
        name: Option<String>,
    },
    CarryDraft,
    ChangeCloudEnvironment {
        source: crate::backend_id::ThreadKey,
        environment: Option<codex_app_server_client::SavedEnvironment>,
    },
}

pub(crate) use super::backend_preferences::BackendPreferenceContext;

impl App {
    pub(super) async fn release_abandoned_startup(&mut self, backends: &mut BackendSessions) {
        let Some(current) = self.task_root else {
            return;
        };
        let overview = &mut self.threads.overview;
        let pending = &mut overview.pending_blank_releases;
        pending.remove(&current);
        if self.agents_overview.pending_pin_change.is_some() {
            return;
        }
        if let Some((owner, id)) = overview.unused_startup_thread
            && id != current.thread_id
            && !overview.removed_threads.contains(&id)
        {
            pending.entry(owner.thread(id)).or_default();
        }
        let ready: Vec<_> = pending
            .extract_if(|key, release| {
                backends.is_listening(key.backend_id)
                    && match release {
                        BlankRelease::Queued | BlankRelease::Released => true,
                        BlankRelease::Unsubscribing(_) => false,
                        BlankRelease::RetryAfter(root) => *root != Some(current),
                    }
            })
            .collect();
        for (key, release) in ready {
            self.release_blank_session(backends, key, release).await;
        }
    }

    async fn release_blank_session(
        &mut self,
        backends: &mut BackendSessions,
        key: ThreadKey,
        release: BlankRelease,
    ) {
        let (owner, thread_id) = (key.backend_id, key.thread_id);
        if self.threads.overview.removed_threads.contains(&thread_id)
            || self.current_displayed_thread_id() == Some(thread_id)
        {
            return;
        }
        let tasks = &self.threads.overview;
        let overview = &self.agents_overview;
        if self.side_thread_for_parent(thread_id).is_some()
            || self
                .threads
                .input_states
                .get(&owner.thread(thread_id))
                .is_some_and(ThreadInputState::has_unsent_input)
            || matches!(self.threads.overview.dispatched_requests.get(&thread_id), Some(requests) if !requests.is_empty())
            || overview
                .pins_by_backend
                .get(&owner)
                .is_some_and(|pins| pins.ids(self, owner).any(|id| *id == thread_id))
            || tasks.established_tasks.contains(&thread_id)
            || matches!(tasks.listed(thread_id), Some(row) if super::agents_overview::has_task_content(row))
        {
            self.threads.overview.clear_unused_startup(thread_id);
            return;
        }
        if matches!(release, BlankRelease::Released) {
            self.discard_blank_session(key).await;
            return;
        }
        if !tasks.blank_sessions.contains_key(&thread_id) {
            // A superseded launch was already unsubscribed before attachment.
            if tasks.is_unused_startup(thread_id) {
                self.remove_agents_overview_thread(thread_id);
            }
            return;
        }
        self.threads.overview.clear_unused_startup(thread_id);
        let server = backends.session_at_mut(backends.registered_slot(owner));
        let release = if matches!(server.request_handle(), AppServerRequestHandle::Cloud(_)) {
            self.cancel_cloud_inventory_refresh(server).await;
            match self.unsubscribe_idle_thread(server, thread_id).await {
                Ok(true) => return self.discard_blank_session(key).await,
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!(%thread_id, %error, "failed to unsubscribe blank thread");
                    BlankRelease::RetryAfter(self.task_root)
                }
            }
        } else {
            BlankRelease::Unsubscribing(server.blank_unsubscribe(thread_id))
        };
        self.threads
            .overview
            .pending_blank_releases
            .insert(key, release);
    }

    async fn discard_blank_session(&mut self, key: ThreadKey) {
        let id = key.thread_id;
        self.threads.input_states.remove(&key);
        if let Some(ids) = self.agents_overview.retry_reads.get_mut(&key.backend_id) {
            ids.remove(&id);
        }
        // Unsubscribing is not a deletion. Another client can still start work on this ID.
        let overview = &mut self.threads.overview;
        overview.blank_sessions.remove(&id);
        overview.pending_blank_releases.remove(&key);
        overview.threads.remove(&id);
        overview.refresh_thread_ids.remove(&id);
        overview.refresh_notifications.remove(&id);
        overview.dispatched_requests.remove(&id);
        overview.selected_permission_profiles.remove(&id);
        overview.requested_permission_profiles.remove(&id);
        overview.usage.remove(&id);
        overview.update_draft(id, /*has_draft*/ false);
        self.discard_thread_local_state(id).await;
        self.repaint_agents_overview();
    }

    pub(super) fn remember_attached_host_project(&mut self, app_server: &AppServerSession) {
        if !app_server.uses_remote_workspace()
            && !crate::uses_remote_workspace_or_environment(
                &self.app_server_target,
                &self.environment_manager,
            )
        {
            self.backend_preference_context.local_cwd =
                Some(self.chat_widget.config_ref().cwd.to_path_buf());
        }
    }

    pub(super) async fn new_thread_host_preference(&self) -> Option<&str> {
        let defaults = &self.local_settings.tui.default_hosts;
        if defaults.is_empty() {
            return None;
        }
        let (project, user) = self.backend_preference_context.scope().await?;
        defaults.get(&project)?.get(&user).map(String::as_str)
    }

    pub(super) async fn preferred_cloud_environment(
        &self,
        settings: &crate::local_settings::LocalSettings,
        app_server: &AppServerSession,
    ) -> Option<codex_app_server_client::SavedEnvironment> {
        self.backend_preference_context
            .cloud_environment(settings, &app_server.request_handle())
            .await
    }

    pub(super) async fn other_new_session_backend(
        &self,
        backends: &BackendSessions,
    ) -> Option<crate::backend_id::BackendId> {
        backends
            .preferred_listening_backend(self.new_thread_host_preference().await)
            .filter(|owner| *owner != self.selected_backend_id())
    }

    pub(super) fn backend_draft(&self) -> Option<ThreadId> {
        self.current_blank_editor()
            .filter(|_| self.voice_owner_thread_id().is_none())
    }

    pub(super) fn current_blank_editor(&self) -> Option<ThreadId> {
        if !self.chat_widget.can_choose_new_backend() {
            return None;
        }
        let thread_id = self.current_displayed_thread_id()?;
        let store = self
            .threads
            .thread_event_channels
            .get(&thread_id)?
            .store
            .try_lock()
            .ok()?;
        (store.session.is_some() && store.latest_turn_id.is_none()).then_some(thread_id)
    }

    pub(super) async fn start_new_session_on_other_backend(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        owner: crate::backend_id::BackendId,
        session: NewBackendSession,
    ) -> Result<(), String> {
        let previous_thread = self.current_displayed_thread_id();
        let mut fresh_draft = None;
        let result = Box::pin(self.switch_to_new_backend_session(
            tui,
            backends,
            owner,
            session,
            &mut fresh_draft,
        ))
        .await;
        // A config reload can fail between waits. Keep late Enter off the source too.
        if self.chat_widget.take_cloud_handoff_confirmation().is_some() && result.is_err() {
            let events = tui.event_stream();
            let _ = finish_failed_cloud_switch(self, tui, events).await;
        }
        if let Some(draft) = fresh_draft {
            let opened_new_session = self.current_displayed_thread_id() != previous_thread;
            draft
                .handoff_after_navigation(tui, &mut self.chat_widget, opened_new_session)
                .await;
        }
        result
    }

    async fn switch_to_new_backend_session(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        owner: crate::backend_id::BackendId,
        session: NewBackendSession,
        fresh_draft: &mut Option<StartupDraftPump>,
    ) -> Result<(), String> {
        let slot = backends
            .listening_slot(owner)
            .ok_or("That connection is unavailable. Choose another and try again.")?;
        if self.windows_sandbox_blocks_thread_switch()
            || self.reject_pending_permission_root_switch()
        {
            return Ok(());
        }
        if self.voice_owner_thread_id().is_some() {
            return Err("End the voice call before switching.".into());
        }
        let displayed_thread = self.current_displayed_thread_id();
        let outgoing_owner = self.selected_backend_id();
        let outgoing_slot = backends.registered_slot(outgoing_owner);
        let switching_backend = owner != outgoing_owner;
        let mut settings = if !switching_backend {
            self.backend_settings()
        } else {
            backends
                .settings
                .get(&owner)
                .cloned()
                .ok_or("Connection settings are unavailable.")?
        };
        if settings.target == AppServerTarget::Cloud && self.chat_widget.thread_id().is_some() {
            self.remember_attached_host_project(backends.session_at(outgoing_slot));
        }
        let preference = if matches!(session, NewBackendSession::CarryDraft)
            && let Some(key) = backends.preference_key(slot)
        {
            self.backend_preference_context
                .scope()
                .await
                .map(|(project, user)| (project, user, key.to_owned()))
        } else {
            None
        };
        let user_config_path = self.local_settings.user_config_path.clone();
        let responsive_cloud_switch = settings.target == AppServerTarget::Cloud
            && !matches!(session, NewBackendSession::Fresh { .. });
        let cloud_draft = match &session {
            NewBackendSession::ChangeCloudEnvironment { source, .. } => Some(*source),
            NewBackendSession::CarryDraft | NewBackendSession::Fresh { .. } => None,
        };
        let environment_preference = if cloud_draft.is_some() {
            self.backend_preference_context.scope().await
        } else {
            None
        };
        let (name, mut draft, saved_environment) = match session {
            NewBackendSession::Fresh { name } => {
                *fresh_draft = Some(StartupDraftPump::for_new_session(
                    tui,
                    &settings.local_settings,
                    settings.config.cwd.as_path(),
                    self.draft_command_center(tui, name.as_deref()),
                ));
                (name, None, None)
            }
            NewBackendSession::CarryDraft => (
                self.chat_widget.thread_name(),
                (!responsive_cloud_switch).then(|| self.chat_widget.composer_draft_snapshot()),
                displayed_thread
                    .and_then(|id| self.threads.overview.draft_cloud_environments.get(&id))
                    .filter(|(backend, _)| {
                        settings.target != AppServerTarget::Cloud || *backend == owner
                    })
                    .cloned(),
            ),
            NewBackendSession::ChangeCloudEnvironment { environment, .. } => (
                self.chat_widget.thread_name(),
                None,
                environment.map(|env| (owner, env)),
            ),
        };
        self.cancel_cloud_selection();
        self.cancel_cloud_inventory_refresh(backends.session_at(slot))
            .await;
        let destination = backends.session_at_mut(slot);
        let clipboard_after_bootstrap = if destination.remote_cwd_override().is_some() {
            // An explicit remote directory can open the trust prompt after bootstrap.
            ClipboardHandoff::SettleBeforeNextView
        } else {
            ClipboardHandoff::ContinueEditing
        };
        let enabled_at_startup = self.chat_widget.statusline_feature_enabled;
        let context = self.backend_preference_context.clone();
        let local_settings = self.local_settings.clone();
        let handle = destination.request_handle();
        let bootstrap = async {
            let saved_environment = match saved_environment {
                Some(environment) => Some(environment),
                None if settings.target == AppServerTarget::Cloud && cloud_draft.is_none() => {
                    context
                        .cloud_environment(&local_settings, &handle)
                        .await
                        .map(|env| (owner, env))
                }
                None => None,
            };
            let mut bootstrap = destination
                .bootstrap_for_new_thread(&settings.config)
                .await
                .map_err(|error| format!("Failed to prepare the new conversation: {error}"))?;
            if switching_backend {
                bootstrap
                    .check_managed_statusline(destination, enabled_at_startup)
                    .await;
            }
            Ok::<_, String>((bootstrap, saved_environment))
        };
        let Some((bootstrap, saved_environment)) = if responsive_cloud_switch {
            let events = tui.event_stream();
            wait_for_cloud_switch(self, tui, bootstrap, events, clipboard_after_bootstrap).await
        } else {
            StartupDraftPump::run_during_navigation(fresh_draft.as_mut(), tui, bootstrap)
                .await
                .map(Some)
        }?
        else {
            return Ok(());
        };
        let destination_cwd = settings.config.cwd.to_path_buf();
        if let Err(control) = self
            .confirm_directory_trust_for_target(
                tui,
                destination,
                &settings.target,
                &settings.local_settings,
                &mut settings.config,
                &destination_cwd,
                crate::onboarding::DirectoryTrustOptions {
                    cancel: displayed_thread
                        .map(|_| crate::onboarding::TrustCancelAction::CurrentTask),
                    ..Default::default()
                },
                fresh_draft.as_mut(),
            )
            .await
        {
            if responsive_cloud_switch {
                let events = tui.event_stream();
                if finish_failed_cloud_switch(self, tui, events)
                    .await
                    .is_break()
                {
                    return Ok(());
                }
            }
            if matches!(control, AppRunControl::Exit(_)) {
                self.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
            }
            return Ok(());
        }
        let loaded = if fresh_draft.is_some() {
            StartupDraftPump::run_during_navigation(
                fresh_draft.as_mut(),
                tui,
                Box::pin(self.load_new_session_config_from(
                    destination,
                    &settings,
                    destination_cwd,
                    /*cloud_switch*/ None,
                )),
            )
            .await
        } else {
            self.load_new_session_config_from(
                destination,
                &settings,
                destination_cwd,
                responsive_cloud_switch.then_some(&mut *tui),
            )
            .await
        };
        let Some((config, local_settings, choices)) =
            loaded.map_err(|error| format!("Failed to read new session defaults: {error}"))?
        else {
            return Ok(());
        };
        if let Some(draft) = fresh_draft.as_mut() {
            draft.apply_settings(&local_settings, config.cwd.as_path());
        }
        let host_project_cwd = self.backend_preference_context.local_cwd.clone();
        let cloud_start = match &saved_environment {
            Some((backend, env)) if *backend == owner => {
                crate::app_server_session::CloudThreadStart::Saved(env.id.clone())
            }
            _ => crate::app_server_session::CloudThreadStart::Project(host_project_cwd.as_deref()),
        };
        let start = destination
            .start_thread_with_environment(
                crate::session_start::SessionStartConfig {
                    local_settings: &local_settings,
                    config: &config,
                },
                crate::app_server_session::ThreadStartChoices::Launch(&choices),
                /*session_start_source*/ None,
                /*remote_cwd_override*/ None,
                /*selected_profile*/ None,
                cloud_start,
            )
            .map_err(|error| format!("Failed to start the new conversation: {error}"));
        let Some((started, thread)) = if responsive_cloud_switch {
            let events = tui.event_stream();
            wait_for_cloud_switch(
                self,
                tui,
                start,
                events,
                ClipboardHandoff::SettleBeforeNextView,
            )
            .await
        } else {
            StartupDraftPump::run_during_navigation(fresh_draft.as_mut(), tui, start)
                .await
                .map(Some)
        }?
        else {
            return Ok(());
        };
        if responsive_cloud_switch {
            draft = Some(self.chat_widget.composer_draft_snapshot());
        }
        let confirmation = self.chat_widget.take_cloud_handoff_confirmation();
        let destination_thread = started.session.thread_id;
        let target = owner.thread(destination_thread);
        let prepare = async {
            self.claim_started_thread(destination, destination_thread)
                .await?;
            if !switching_backend {
                return Ok(None);
            }
            let handoff = self.chat_widget.pause_input_for_resume_handoff();
            self.prepare_resume_handoff(tui, handoff).await.map(Some)
        };
        let _handoff = match prepare.await {
            Ok(handoff) => handoff,
            Err(error) => {
                if responsive_cloud_switch {
                    let events = tui.event_stream();
                    if finish_failed_cloud_switch(self, tui, events)
                        .await
                        .is_break()
                    {
                        return Ok(());
                    }
                }
                return Err(format!("Failed to open the new conversation: {error}"));
            }
        };
        let outgoing_has_queue = self.chat_widget.has_queued_follow_up_messages();
        if switching_backend {
            self.switch_backend_context(
                tui,
                backends,
                slot,
                started.session.thread_id,
                settings,
                Some((bootstrap, config.cwd.to_path_buf())),
            )
            .await;
        }
        let destination = backends.session_at_mut(slot);
        let adopted = crate::boxed_future!(self.adopt_fresh_session(
            tui,
            destination,
            PreparedFreshSession {
                provider_fallback: choices.provider_fallback,
                provider_warning: choices.provider_warning,
                started,
                thread,
                config,
                local_settings,
                saved_cloud_environment: saved_environment.clone(),
            },
            if switching_backend {
                ThreadAttachPresentation::FreshAfterClear
            } else {
                ThreadAttachPresentation::FreshWithDraft
            },
            /*initial_user_message*/ None,
            name,
        ))
        .await;
        if let Some(source) = cloud_draft
            && source.backend_id == destination.backend_id()
            && self.current_displayed_thread_id() == Some(destination_thread)
        {
            destination.move_staged_cloud_settings(source.thread_id, destination_thread);
            self.chat_widget.sync_model_commands();
            self.chat_widget.refresh_status_surfaces();
        }
        if !backends.session_at_mut(slot).uses_remote_workspace()
            && self.current_displayed_thread_id() == Some(destination_thread)
        {
            let cwd = self.config.cwd.to_path_buf();
            self.review_folder_hooks_after_attach(backends.session_at_mut(slot), cwd)
                .await;
        }
        tui.set_notification_settings(
            self.local_settings.tui.notification_settings.method,
            self.local_settings.tui.notification_settings.condition,
        );
        if let Some(draft) = draft {
            if responsive_cloud_switch {
                self.chat_widget.restore_cloud_switch_draft(draft);
                if !adopted || self.thread_views.current_key() != Some(target) {
                    let events = tui.event_stream();
                    let _ = finish_failed_cloud_switch(self, tui, events).await;
                    return Ok(());
                }
                if let Some(confirmed) = confirmation {
                    self.chat_widget.confirm_cloud_draft(confirmed);
                }
            } else {
                self.chat_widget.restore_startup_draft(draft);
            }
            // Another Cloud client may have started a turn on the source while we
            // opened this environment. Keep that thread and its local input accessible.
            if let Some(thread_id) = displayed_thread
                && cloud_draft.is_none()
                && !outgoing_has_queue
                && self.current_displayed_thread_id() == Some(destination_thread)
                && self
                    .threads
                    .overview
                    .blank_sessions
                    .contains_key(&thread_id)
            {
                let source = outgoing_owner.thread(thread_id);
                let center = &self.agents_overview;
                if center.cloud_rows.contains(source) {
                    center.view().revealed_threads.retain(|k| *k != source);
                    self.update_cloud_rows(tui, backends);
                }
                let outgoing = backends.session_at_mut(outgoing_slot);
                self.cancel_cloud_inventory_refresh(outgoing).await;
                match self.unsubscribe_idle_thread(outgoing, thread_id).await {
                    Ok(true) => {
                        // A queued read still has the source draft's name. Invalidate
                        // that refresh without hiding future activity on the source.
                        if self
                            .agents_overview
                            .active_refresh
                            .is_some_and(|(_, id)| id == outgoing_owner)
                        {
                            self.cancel_agents_overview_refresh(outgoing_owner);
                        }
                        self.discard_blank_session(source).await;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "failed to unsubscribe replaced blank thread {thread_id}")
                    }
                }
            }
        }
        if self.current_displayed_thread_id() == Some(destination_thread)
            && let Some((project, user, key)) = preference
        {
            let result = ConfigEditsBuilder::for_config_path(user_config_path.as_path())
                .with_edits([crate::legacy_core::config::edit::ConfigEdit::SetPath {
                    segments: vec![
                        "tui".into(),
                        "default_hosts".into(),
                        project.clone(),
                        user.clone(),
                    ],
                    value: toml_edit::value(key.clone()),
                }])
                .apply()
                .await;
            match result {
                Ok(()) => {
                    for settings in std::iter::once(&mut self.local_settings).chain(
                        backends
                            .settings
                            .values_mut()
                            .map(|settings| &mut settings.local_settings),
                    ) {
                        settings
                            .tui
                            .default_hosts
                            .entry(project.clone())
                            .or_default()
                            .insert(user.clone(), key.clone());
                    }
                }
                Err(error) => self.chat_widget.add_error_message(format!(
                    "Switched, but could not save the default for this project: {error}"
                )),
            }
        }
        if self.current_displayed_thread_id() == Some(destination_thread)
            && let Some((project, user)) = environment_preference
        {
            let segments = vec![
                "tui".into(),
                "default_cloud_environments".into(),
                project.clone(),
                user.clone(),
            ];
            let id = saved_environment
                .as_ref()
                .map(|(_, environment)| environment.id.clone());
            let edit = match &id {
                Some(id) => crate::legacy_core::config::edit::ConfigEdit::SetPath {
                    segments,
                    value: toml_edit::value(id.clone()),
                },
                None => crate::legacy_core::config::edit::ConfigEdit::ClearPath { segments },
            };
            match ConfigEditsBuilder::for_config_path(user_config_path.as_path())
                .with_edits([edit])
                .apply()
                .await
            {
                Ok(()) => {
                    for settings in std::iter::once(&mut self.local_settings).chain(
                        backends
                            .settings
                            .values_mut()
                            .map(|settings| &mut settings.local_settings),
                    ) {
                        let defaults = &mut settings.tui.default_cloud_environments;
                        if let Some(id) = &id {
                            defaults
                                .entry(project.clone())
                                .or_default()
                                .insert(user.clone(), id.clone());
                        } else if let Some(users) = defaults.get_mut(&project) {
                            users.remove(&user);
                            if users.is_empty() {
                                defaults.remove(&project);
                            }
                        }
                    }
                }
                Err(error) => self.chat_widget.add_error_message(format!(
                    "Switched, but could not save the default for this project: {error}"
                )),
            }
        }
        if responsive_cloud_switch && switching_backend {
            finish_cloud_handoff(self, tui, target).await;
        }
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(super) async fn claim_started_thread(
        &mut self,
        server: &mut AppServerSession,
        thread_id: ThreadId,
    ) -> Result<()> {
        let result = self.claim_thread_owner(server.backend_id().thread(thread_id));
        if result.is_ok() {
            self.revalidate_cloud_account_skills(server).await;
        }
        if result.is_err()
            && let Err(err) = server.thread_unsubscribe(thread_id).await
        {
            tracing::warn!(%err, "failed to release conflicting conversation");
        }
        result
    }

    /// Check a start or fork response before it can replace the selected conversation.
    pub(super) async fn accept_primary_session(
        &mut self,
        server: &mut AppServerSession,
        result: Result<AppServerStartedThread>,
    ) -> Result<AppServerStartedThread> {
        let started = result?;
        self.claim_started_thread(server, started.session.thread_id)
            .await?;
        Ok(started)
    }

    // Both create and resume call this after the destination thread is ready.
    pub(super) async fn switch_backend_context(
        &mut self,
        tui: &mut tui::Tui,
        backends: &mut BackendSessions,
        destination_slot: SessionSlot,
        thread_id: ThreadId,
        settings: super::resume_preparation::BackendSettings,
        bootstrap: Option<(AppServerBootstrap, PathBuf)>,
    ) {
        let outgoing = self.selected_backend_id();
        self.saved_openings.abandon();
        self.capture_root_for_navigation().await;
        self.capture_session_inputs().await;
        for channel in self.threads.thread_event_channels.values_mut() {
            channel.backend_id.get_or_insert(outgoing);
        }
        backends.settings.insert(outgoing, self.backend_settings());
        let key = backends
            .session_at(destination_slot)
            .backend_id()
            .thread(thread_id);
        let outgoing_session = backends.session_at_mut(backends.registered_slot(outgoing));
        // Switching backends does not replace the outgoing worker's foreground attachment.
        // Let its restored turn finish normally while its widget's probe is suspended.
        if let Some(crate::chatwidget::PendingCloudStatus::CheckingIdle(_, probe)) =
            &self.chat_widget.pending_cloud_status
            && let Some(source) = self.current_displayed_thread_id()
            && let AppServerRequestHandle::Cloud(handle) = outgoing_session.request_handle()
        {
            probe.abort();
            let _ = handle.unsubscribe_if_idle(source.to_string()).await;
        }
        self.detach_idle_threads_for_navigation(outgoing_session, key)
            .await;
        let destination = backends.session_at_mut(destination_slot);
        self.save_active_thread_state().await;
        if bootstrap.is_some() {
            if (self.thread_views.current().parked.is_some() || self.retains_current_side())
                && self.reset_thread_event_state_for(Some(key)).await
            {
                // The destination bootstrap updates widget-local account and connection settings.
                // Transfer terminal state to its staging widget before applying those settings.
                let init = self.chatwidget_init_for_forked_or_resumed_thread(
                    tui,
                    settings.config.clone(),
                    /*initial_user_message*/ None,
                );
                self.thread_views.insert(
                    key,
                    super::thread_views::ThreadView::new(ChatWidget::new_with_app_event(init)),
                );
                self.select_loaded_view(key);
            }
            self.clear_active_thread().await;
            if self.selected_backend_id() != key.backend_id {
                self.thread_views.bind_pending(key.backend_id);
            }
        }
        self.threads.overview.search_matches.clear();
        self.agents_overview.pending_usage = None;
        self.reset_agents_overview_usage_for_backend_switch();
        self.agents_overview.usage_disabled = false;
        self.app_event_tx = self.app_event_tx.new_scope(self.app_event_tx.channel());
        self.app_server_target = settings.target;
        self.adopt_runtime_overrides(settings.runtime);
        self.refresh_transcript_document_links();
        self.reconnect = Default::default();
        if let Ok(mut state) = self.agents_overview.view_state.lock() {
            state.connection_notice = None;
            state.has_more = self.agents_overview.has_more(&self.backend_registry);
            state.restart_history_search();
        }
        self.rate_limit_hard_stop_generation = self.rate_limit_hard_stop_generation.wrapping_add(1);
        self.rate_limit_refresh_state.invalidate_recovery();
        self.account_email_request_id = None;
        self.file_search.on_user_query(String::new());
        let Some((bootstrap, cwd)) = bootstrap else {
            return;
        };
        self.bind_backend_workspace(destination, cwd);
        self.bind_account(destination, bootstrap);
    }

    pub(super) fn bind_account(&mut self, host: &AppServerSession, bootstrap: AppServerBootstrap) {
        self.chat_widget.statusline_blocked_by_policy =
            bootstrap.required_statusline_enabled == Some(false);
        self.model_catalog = Arc::new(
            ModelCatalog::from_catalogs(host.catalogs.clone())
                .for_backend(host.backend_id(), &mut self.provider_writes)
                .with_collaboration_modes(bootstrap.collaboration_modes),
        );
        self.feedback_audience = bootstrap.feedback_audience;
        self.chat_widget.requires_openai_auth = bootstrap.requires_openai_auth;
        self.chat_widget.invalidate_security_setup();
        self.chat_widget.forget_inherited_quota_provider();
        self.chat_widget.update_account_state(
            bootstrap.status_account_display,
            bootstrap.plan_type,
            bootstrap.has_chatgpt_account,
            matches!(bootstrap.auth_mode, Some(TelemetryAuthMode::Chatgpt)),
        );
    }

    pub(super) async fn cancel_cloud_inventory_refresh(&mut self, session: &AppServerSession) {
        let owner = session.backend_id();
        if (self
            .agents_overview
            .active_refresh
            .is_some_and(|(_, backend)| backend == owner)
            || self
                .agents_overview
                .pending_refresh_backends
                .contains(&owner))
            && matches!(session.request_handle(), AppServerRequestHandle::Cloud(_))
            && let Some(task) = self.cancel_agents_overview_refresh(owner)
        {
            // The native worker can release a held list once its caller is dropped.
            let _ = task.await;
        }
    }

    pub(super) fn resume_backend_session<'a>(
        &'a mut self,
        tui: &'a mut tui::Tui,
        backends: &'a mut BackendSessions,
        target: SessionTarget,
    ) -> futures::future::LocalBoxFuture<'a, Result<AppRunControl>> {
        Box::pin(async move {
            // The resume picker also uses this path. Only finish a selection
            // for the task the dock was opening before the handoff.
            let owner = target.backend_id;
            let opening = self.agents_overview.view().opening_task;
            let selection = opening
                .filter(|task| {
                    task.thread_id == target.thread_id && self.workspace_center_owns_input()
                })
                .map(|task| self.docked_selection(task.thread_id));
            if self.overview_selected_index().is_some()
                && matches!(
                    self.backend_registry.request_handle(owner),
                    Some(AppServerRequestHandle::Cloud(_))
                )
                && let Some(thread) = self.threads.overview.listed(target.thread_id)
            {
                let title = super::agents_overview_view::display_title(thread).to_owned();
                self.begin_cloud_open(tui, target.clone(), title)?;
            }
            let result = self
                .resume_backend_session_inner(tui, backends, target)
                .await;
            self.finish_cloud_open(tui);
            if let Some(selection) = selection
                && matches!(result, Ok(AppRunControl::Continue))
                && self.selected_backend_id() == owner
                && let Some(server) = backends.session(owner)
            {
                self.finish_docked_selection(tui, server, selection).await;
            }
            result
        })
    }

    fn resume_backend_session_inner<'a>(
        &'a mut self,
        tui: &'a mut tui::Tui,
        backends: &'a mut BackendSessions,
        target: SessionTarget,
    ) -> futures::future::LocalBoxFuture<'a, Result<AppRunControl>> {
        Box::pin(async move {
            // Release the serial worker before navigation, retaining matches for a failed open.
            if let Ok(mut state) = self.agents_overview.view_state.lock()
                && let Some(search) = &mut state.history
            {
                search.task = None;
                search.starts.clear();
                search.scan_id = uuid::Uuid::new_v4();
                search.loading = false;
            }
            let owner = target.backend_id;
            let outgoing = self.selected_backend_id();
            let key = owner.thread(target.thread_id);
            if let Err(error) = self.check_thread_owner(key) {
                self.add_session_picker_error(error.to_string());
                return Ok(AppRunControl::Continue);
            }
            if owner == outgoing {
                return self
                    .apply_resume_picker_selection(
                        tui,
                        backends.session_at_mut(backends.registered_slot(outgoing)),
                        SessionSelection::Resume(target),
                    )
                    .await;
            }
            if self.windows_sandbox_blocks_thread_switch()
                || self.reject_pending_permission_root_switch()
            {
                return Ok(AppRunControl::Continue);
            }
            if self.voice_owner_thread_id().is_some() {
                self.add_session_picker_error("End the voice call before switching.".into());
                return Ok(AppRunControl::Continue);
            }
            let Some(settings) = backends.settings.get(&owner).cloned() else {
                self.add_session_picker_error(
                    "Connection settings are unavailable. Open the session picker again.".into(),
                );
                return Ok(AppRunControl::Continue);
            };
            let Some(destination_slot) = backends.slot(owner) else {
                self.add_session_picker_error(
                    "The connection for this conversation is unavailable. Open the session picker again.".into(),
                );
                return Ok(AppRunControl::Continue);
            };
            let available = backends.accepts_requests(destination_slot);
            let destination = backends.session_at_mut(destination_slot);
            self.cancel_cloud_selection();
            self.cancel_cloud_inventory_refresh(destination).await;
            let warm = if available {
                match self
                    .prepare_loaded_root(tui, destination, key, &settings, /*picker*/ true)
                    .await
                {
                    Ok(warm) => warm,
                    Err(control) => return Ok(control),
                }
            } else {
                None
            };
            if let Some(prepared) = warm
                && let Some(_handoff) = self
                    .begin_loaded_handoff(tui, destination, key.thread_id)
                    .await
            {
                self.switch_backend_context(
                    tui,
                    backends,
                    destination_slot,
                    key.thread_id,
                    settings,
                    /*bootstrap*/ None,
                )
                .await;
                let destination = backends.session_at_mut(destination_slot);
                self.activate_loaded_root(tui, destination, key, prepared)
                    .await;
                self.bind_backend_workspace(destination, self.config.cwd.to_path_buf());
                return Ok(AppRunControl::Continue);
            }
            let bootstrap = match self
                .bootstrap_for_backend_switch(tui, backends, destination_slot, &settings)
                .await
            {
                Ok(bootstrap) => bootstrap,
                Err(error) if error.is::<super::cloud_open::Canceled>() => {
                    return Ok(AppRunControl::Continue);
                }
                Err(error) => {
                    self.add_session_picker_error(error.to_string());
                    return Ok(AppRunControl::Continue);
                }
            };
            let destination = backends.session_at_mut(destination_slot);
            let prepared = match self
                .prepare_target_session(tui, destination, &target, ResumeSource::Backend(&settings))
                .await
            {
                Ok(prepared) => prepared,
                Err(control) => return Ok(control),
            };
            let handoff = self.chat_widget.pause_input_for_resume_handoff();
            let _handoff = self.prepare_resume_handoff(tui, handoff).await?;
            self.switch_backend_context(
                tui,
                backends,
                destination_slot,
                target.thread_id,
                settings,
                Some((bootstrap, prepared.config.cwd.to_path_buf())),
            )
            .await;
            let destination = backends.session_at_mut(destination_slot);
            let control = self
                .activate_prepared_session_after_clear(
                    tui,
                    destination,
                    prepared,
                    super::session_lifecycle::ResumeOrigin::BackendSwitch,
                )
                .await?;
            tui.frame_requester().schedule_frame();
            Ok(control)
        })
    }
}
