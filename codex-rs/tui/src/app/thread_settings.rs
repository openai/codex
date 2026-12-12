//! Thread settings sync between TUI-local state and app-server thread state.

use super::App;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event::PermissionProfileSelection;
use crate::app_server_session::AppServerSession;
use crate::backend_id::ThreadKey;
use crate::chatwidget::cyber_model_approval_reviewer;
use crate::session_state::ThreadSessionState;
use codex_app_server_protocol::ApprovalsReviewer as AppServerApprovalsReviewer;
use codex_app_server_protocol::AskForApproval as AppServerAskForApproval;
use codex_app_server_protocol::ThreadSettings;
use codex_app_server_protocol::ThreadSettingsUpdateParams;
use codex_app_server_protocol::ThreadSettingsUpdatedNotification;
use codex_config::types::ApprovalsReviewer;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ModeKind;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;

impl App {
    pub(super) async fn sync_active_thread_model_setting(
        &mut self,
        app_server: &mut AppServerSession,
        model: String,
        effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    ) {
        let Some(mut params) = self.active_thread_model_setting_update_params(model) else {
            return;
        };
        params.effort = effort;
        self.send_model_settings_update(app_server, params).await;
    }

    pub(super) async fn send_model_settings_update(
        &mut self,
        app_server: &mut AppServerSession,
        params: ThreadSettingsUpdateParams,
    ) -> bool {
        let defaulted_to_auto_review = params.approvals_reviewer
            == Some(AppServerApprovalsReviewer::AutoReview)
            && (self.chat_widget.config_ref().approvals_reviewer != ApprovalsReviewer::AutoReview
                || AppServerAskForApproval::from(
                    self.chat_widget
                        .config_ref()
                        .permissions
                        .approval_policy
                        .value(),
                ) != AppServerAskForApproval::OnRequest);
        let pending_cyber_profile =
            params
                .permissions
                .as_ref()
                .map(|profile_id| PermissionProfileSelection {
                    profile_id: profile_id.clone(),
                    approval_policy: params.approval_policy,
                    approvals_reviewer: params
                        .approvals_reviewer
                        .map(codex_app_server_protocol::ApprovalsReviewer::to_core),
                    display_label: profile_id.clone(),
                });
        let settings_updated = self.send_thread_settings_update(app_server, params).await;
        if settings_updated
            && let (Some(thread_id), Some(selection)) =
                (self.active_thread_id(), pending_cyber_profile)
        {
            self.threads
                .pending_server_profiles
                .insert(thread_id, selection);
        }
        if defaulted_to_auto_review && settings_updated {
            self.app_event_tx.send(AppEvent::CyberModelAutoReviewNotice);
        }
        settings_updated
    }

    pub(super) fn active_thread_model_setting_update_params(
        &self,
        model: String,
    ) -> Option<ThreadSettingsUpdateParams> {
        let thread_id = self.active_thread_id()?;
        let is_cyber_model = self.model_catalog.try_list_models().is_ok_and(|models| {
            models.iter().any(|preset| {
                preset.model == model
                    && preset.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
            })
        });

        let mut params = ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            model: Some(model),
            collaboration_mode: Some(self.chat_widget.effective_collaboration_mode()),
            ..ThreadSettingsUpdateParams::default()
        };

        if is_cyber_model {
            let workspace_profile = PermissionProfile::workspace_write();
            let workspace_allowed = self
                .config
                .permissions
                .can_set_permission_profile(&workspace_profile)
                .is_ok()
                && self.config.is_permission_profile_allowed(
                    BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
                    &workspace_profile,
                );

            if workspace_allowed && let Some(reviewer) = cyber_model_approval_reviewer(&self.config)
            {
                params.permissions = Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string());
                params.approval_policy = Some(AppServerAskForApproval::OnRequest);
                params.approvals_reviewer = Some(reviewer.into());
            }
        }

        Some(params)
    }

    pub(super) async fn sync_active_thread_reasoning_setting(
        &mut self,
        app_server: &mut AppServerSession,
        effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    ) {
        let Some(params) = self.active_thread_reasoning_setting_update_params(effort) else {
            return;
        };
        self.send_thread_settings_update(app_server, params).await;
    }

    pub(super) fn active_thread_reasoning_setting_update_params(
        &self,
        effort: Option<codex_protocol::openai_models::ReasoningEffort>,
    ) -> Option<ThreadSettingsUpdateParams> {
        let thread_id = self.active_thread_id()?;
        Some(ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            effort,
            collaboration_mode: Some(self.chat_widget.current_collaboration_mode().clone()),
            ..ThreadSettingsUpdateParams::default()
        })
    }

    pub(super) async fn sync_active_thread_plan_mode_reasoning_setting(
        &mut self,
        app_server: &mut AppServerSession,
    ) {
        let Some(thread_id) = self.active_thread_id() else {
            return;
        };
        let params = ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            collaboration_mode: Some(self.chat_widget.effective_collaboration_mode()),
            ..ThreadSettingsUpdateParams::default()
        };
        self.send_thread_settings_update(app_server, params).await;
    }

    pub(super) async fn sync_override_turn_context_settings(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        op: &AppCommand,
    ) {
        let AppCommand::OverrideTurnContext {
            cwd,
            approval_policy,
            approvals_reviewer,
            permission_profile: _,
            active_permission_profile,
            model,
            effort,
            summary,
            service_tier,
            collaboration_mode,
        } = op
        else {
            return;
        };

        let params = ThreadSettingsUpdateParams {
            thread_id: thread_id.to_string(),
            cwd: cwd.clone(),
            approval_policy: *approval_policy,
            approvals_reviewer: approvals_reviewer.map(AppServerApprovalsReviewer::from),
            permissions: active_permission_profile
                .as_ref()
                .map(|profile| profile.id.clone()),
            model: model.clone(),
            effort: effort.clone().unwrap_or_default(),
            summary: *summary,
            service_tier: service_tier.clone(),
            collaboration_mode: collaboration_mode.clone(),
            ..ThreadSettingsUpdateParams::default()
        };
        self.send_thread_settings_update(app_server, params).await;
    }

    // Retained blank sessions stay subscribed after their event channels are cleared.
    pub(super) async fn update_retained_blank_settings(
        &mut self,
        key: ThreadKey,
        notification: &ThreadSettingsUpdatedNotification,
    ) {
        let thread_id = key.thread_id;
        if !self
            .threads
            .overview
            .blank_sessions
            .contains_key(&thread_id)
            || self.threads.thread_event_channels.contains_key(&thread_id)
        {
            return;
        }
        self.apply_thread_settings_to_cached_session(thread_id, &notification.thread_settings)
            .await;
        if let Some(input) = self.threads.input_states.get_mut(&key) {
            input.pending_thread_settings = Some(notification.clone());
        }
    }

    pub(super) async fn apply_thread_settings_to_cached_session(
        &mut self,
        thread_id: ThreadId,
        settings: &ThreadSettings,
    ) {
        let Ok(cwd) = crate::app_server_session::decode_thread_cwd(
            &settings.cwd,
            self.backend_registry.thread_path_convention(thread_id),
        ) else {
            return;
        };
        if let Some(blank) = self.threads.overview.blank_sessions.get_mut(&thread_id) {
            apply_thread_settings_to_session(&mut blank.session, settings, &cwd);
        }
        if let Some(channel) = self.threads.thread_event_channels.get(&thread_id) {
            let mut store = channel.store.lock().await;
            if let Some(session) = store.session.as_mut() {
                apply_thread_settings_to_session(session, settings, &cwd);
            }
        }
    }

    pub(super) async fn send_thread_settings_update(
        &mut self,
        app_server: &mut AppServerSession,
        params: ThreadSettingsUpdateParams,
    ) -> bool {
        if !thread_settings_update_has_changes(&params) {
            return false;
        }
        let thread_id = ThreadId::from_string(&params.thread_id).ok();
        let changes_permissions = params.cwd.is_some()
            || params.approval_policy.is_some()
            || params.approvals_reviewer.is_some()
            || params.sandbox_policy.is_some()
            || params.permissions.is_some();
        if changes_permissions
            && thread_id.is_some_and(|id| self.threads.pending_server_profiles.contains_key(&id))
        {
            return false;
        }
        let track = thread_id == self.active_thread_id()
            && thread_id == self.chat_widget.thread_id()
            && self.selected_backend_id() == app_server.backend_id()
            && self.chat_widget.model_welcome.is_some();
        let sent = track.then(|| Box::new(params.clone()));
        match app_server.thread_settings_update(params).await {
            Ok(settings_updated) => {
                if settings_updated && let Some(sent) = sent {
                    self.track_welcome_write(sent);
                }
                if settings_updated
                    && changes_permissions
                    && let Some(thread_id) = thread_id
                {
                    self.threads
                        .overview
                        .requested_permission_profiles
                        .remove(&thread_id);
                }
                settings_updated
            }
            Err(err) => {
                tracing::warn!("failed to update app-server thread settings from TUI: {err}");
                self.chat_widget
                    .add_error_message(format!("Failed to update thread settings: {err}"));
                false
            }
        }
    }
}

pub(super) fn apply_thread_settings_to_session(
    session: &mut ThreadSessionState,
    settings: &ThreadSettings,
    cwd: &codex_utils_path_uri::PathUri,
) {
    let permission_profile = match settings.sandbox_policy.permission_profile_for_cwd(cwd) {
        Ok(profile) => profile,
        Err(err) => {
            tracing::warn!(%err, "Invalid sandbox policy in thread settings");
            return;
        }
    };
    if settings.collaboration_mode.mode == ModeKind::Default {
        session.model = settings.model.clone();
        session.reasoning_effort = settings.effort.clone();
    }
    session.model_provider_id = settings.model_provider.clone();
    session.service_tier = settings.service_tier.clone();
    session.approval_policy = settings.approval_policy;
    session.approvals_reviewer = settings.approvals_reviewer.to_core();
    session.confirmed_permissions = Some(crate::session_state::ConfirmedPermissions::from_update(
        settings,
        &permission_profile,
        cwd,
        session.confirmed_permissions.as_deref(),
    ));
    session.permission_profile = permission_profile;
    session.active_permission_profile = settings.active_permission_profile.clone().map(Into::into);
    if let Some(environments) = &settings.environments {
        session.default_environment_cwd =
            crate::session_state::default_environment_cwd(environments);
    }
    session.set_cwd_retargeting_implicit_runtime_workspace_root(cwd.clone());
    if let Some(envs) = settings.environments.as_deref()
        && !matches!(envs, [env] if env.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID)
        && let Some(confirmed) = &session.confirmed_permissions
    {
        session.runtime_workspace_roots.clone_from(&confirmed.roots);
    }
    let mut collaboration_mode = settings.collaboration_mode.clone();
    collaboration_mode
        .settings
        .model
        .clone_from(&settings.model);
    collaboration_mode.settings.reasoning_effort = settings.effort.clone();
    session.collaboration_mode = Some(Box::new(collaboration_mode));
    session.thread_settings_confirmed = true;
}

fn thread_settings_update_has_changes(params: &ThreadSettingsUpdateParams) -> bool {
    params.cwd.is_some()
        || params.approval_policy.is_some()
        || params.approvals_reviewer.is_some()
        || params.sandbox_policy.is_some()
        || params.permissions.is_some()
        || params.model.is_some()
        || params.service_tier.is_some()
        || params.effort.is_some()
        || params.summary.is_some()
        || params.collaboration_mode.is_some()
}
