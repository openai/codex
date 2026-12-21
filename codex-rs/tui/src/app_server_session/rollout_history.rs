//! Resume and read-only history loading across rollout formats.

use super::AppServerSession;
use super::AppServerStartedThread;
use super::HistoryHydrationScope;
use super::ResumeClaim;
use super::ResumeModelSettings;
use super::ThreadHistorySupport;
use super::ThreadParamsMode;
use super::ThreadSettingsOwner;
use super::bootstrap_request_error;
use super::is_history_pagination_unsupported;
use super::started_thread_from_resume_response;
use super::thread_resume_params_from_config;
use super::thread_session_state_from_thread_response;
use crate::legacy_core::config::Config;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnsPage;
use codex_config::ConfigLayerSource;
use codex_protocol::ThreadId;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use color_eyre::eyre::Result;
use tokio_util::task::AbortOnDropHandle;

// Bound recovery to recent messages when item paging is unavailable.
const READ_ONLY_HISTORY_TURN_LIMIT: u32 = 100;

pub(crate) enum PreparedNavigation {
    Attached(Box<NavigationResume>),
    Cloud(Box<PreparedCloudNavigation>),
}

/// The scoped handle drops the candidate stream unless the caller commits it.
pub(crate) struct PreparedCloudNavigation {
    pub(crate) started: AppServerStartedThread,
    pub(crate) scoped: codex_app_server_client::CloudRequestHandle,
    pub(crate) metadata: super::AttachmentMetadata,
}

pub(crate) struct NavigationResume {
    pub(crate) thread: AppServerStartedThread,
    pub(crate) replaced_stream: bool,
}

impl AppServerSession {
    /// Read a conflicting thread without taking its writer lease. This is a snapshot, not an
    /// attachment: the caller must not route turns through this session.
    pub(crate) async fn read_thread_for_viewing(
        &mut self,
        config: &Config,
        local_settings: &crate::local_settings::LocalSettings,
        thread_id: ThreadId,
    ) -> Result<(AppServerStartedThread, Option<&'static str>)> {
        let mut thread = if let AppServerRequestHandle::Cloud(handle) = &self.request_handle
            && let Some(result) = handle
                .read_native_thread_for_viewing(&thread_id.to_string())
                .await
        {
            let thread = result?;
            Self::validate_thread_response(&thread, thread_id)?;
            self.remember_read_state(thread_id, /*state*/ None);
            thread
        } else {
            self.thread_read(thread_id, /*include_turns*/ false).await?
        };
        let mut history_notice = None;
        if let Err(error) = self
            .hydrate_initial_thread_history(
                &mut thread,
                /*turn_cursor*/ None,
                /*item_cursor*/ None,
                Some(config),
                Some(local_settings),
                HistoryHydrationScope::Initial,
            )
            .await
        {
            if thread.history_mode == ThreadHistoryMode::Legacy
                || self.thread_params_mode() == ThreadParamsMode::Cloud
            {
                return Err(error);
            }
            // Summary pages retain user messages and final replies without scanning
            // every tool item when the item-paging endpoint is unavailable.
            tracing::warn!("Failed to page read-only thread history; trying summary pages");
            let request_id = self.next_request_id();
            let page: TurnsPage = self
                .request_handle
                .request_typed(ClientRequest::ThreadTurnsList {
                    request_id,
                    params: ThreadTurnsListParams {
                        thread_id: thread_id.to_string(),
                        defer_images: false,
                        cursor: None,
                        limit: Some(READ_ONLY_HISTORY_TURN_LIMIT),
                        sort_direction: Some(SortDirection::Desc),
                        items_view: Some(TurnItemsView::Summary),
                    },
                })
                .await?;
            thread.turns = page.data.into_iter().rev().collect();
            self.history_pagination.remove(&thread_id);
            history_notice = Some(
                "Showing up to 100 recent prompts and final replies. Intermediate messages and tool activity are unavailable.",
            );
        }
        let mut session = thread_session_state_from_thread_response(
            &thread.id,
            thread.environments.as_deref(),
            thread.forked_from_id.clone(),
            thread.name.clone(),
            thread.path.clone(),
            thread.model.clone().unwrap_or_default(),
            thread.model_provider.clone(),
            config.service_tier.clone(),
            AskForApproval::from(config.permissions.approval_policy.value()),
            config.approvals_reviewer,
            config.permissions.permission_profile().clone(),
            /*confirmed_profile*/ None,
            config.permissions.active_permission_profile(),
            super::decode_thread_cwd(&thread.cwd, self.path_convention())?,
            super::decode_workspace_roots(
                &LegacyAppPathString::from_abs_paths(&config.workspace_roots),
                /*local_start*/ false,
            )
            .map_err(color_eyre::eyre::Report::msg)?,
            Vec::new(),
            thread.reasoning_effort,
            local_settings,
        )
        .await
        .map_err(color_eyre::eyre::Report::msg)?;
        session.read_only_history = true;
        self.freeze_viewed_receipt(thread_id);
        Ok((
            AppServerStartedThread {
                session,
                turns: thread.turns,
                blocks_direct_input: false,
                task_tools_available: false,
            },
            history_notice,
        ))
    }

    pub(crate) fn with_local_codex_home(mut self, codex_home: &AbsolutePathBuf) -> Self {
        self.task_tool_capabilities_dir =
            Some(codex_home.join("tui-thread-reference-capabilities"));
        self
    }

    /// Retains trusted embedded-server history metadata for a later resume.
    ///
    /// Remote hints are ignored because another process can migrate the thread before resume.
    pub(crate) fn remember_thread_history_mode(
        &mut self,
        thread_id: ThreadId,
        history_mode: ThreadHistoryMode,
    ) {
        if !self.uses_embedded_app_server() {
            return;
        }
        self.history_pagination
            .entry(thread_id)
            .or_default()
            .history_mode = history_mode;
    }

    pub(crate) async fn resume_thread(
        &mut self,
        local_settings: &crate::local_settings::LocalSettings,
        config: Config,
        thread_id: ThreadId,
        model_settings: ResumeModelSettings,
    ) -> Result<AppServerStartedThread> {
        crate::boxed_future!(self.resume_thread_with_permission_overrides(
            local_settings,
            config,
            thread_id,
            model_settings,
            crate::resume_permissions::ResumePermissions::default(),
        ))
        .await
    }

    /// Prepare a saved Cloud task without displacing the displayed attachment on failure.
    pub(crate) async fn prepare_thread_for_navigation(
        &mut self,
        local_settings: &crate::local_settings::LocalSettings,
        config: Config,
        thread_id: ThreadId,
        model_settings: ResumeModelSettings,
        scope: HistoryHydrationScope<'static>,
        fork_parent: Option<ThreadId>,
    ) -> Result<PreparedNavigation> {
        let visible = scope == HistoryHydrationScope::VisibleCloud;
        let (ThreadParamsMode::Cloud, AppServerRequestHandle::Cloud(handle)) =
            (self.thread_params_mode(), self.request_handle())
        else {
            color_eyre::eyre::ensure!(!visible, "expected a Cloud task");
            let thread =
                Box::pin(self.resume_thread(local_settings, config, thread_id, model_settings))
                    .await?;
            return Ok(PreparedNavigation::Attached(Box::new(NavigationResume {
                thread,
                replaced_stream: false,
            })));
        };
        let params = ThreadResumeParams {
            thread_id: thread_id.to_string(),
            exclude_turns: true,
            ..ThreadResumeParams::default()
        };
        let id = self.next_request_id();
        let (response, scoped) = if visible {
            handle.prepare_visible_thread(id, params).await
        } else {
            handle.prepare_thread_resume(id, params).await
        }
        .map_err(|err| bootstrap_request_error("thread/resume failed during TUI bootstrap", err))?;
        Self::validate_thread_response(&response.thread, thread_id)?;
        if let Some(parent) = fork_parent {
            let thread = &response.thread;
            let source = thread.forked_from_id.as_ref();
            color_eyre::eyre::ensure!(
                source.is_none_or(|id| id == &parent.to_string())
                    && !thread.ephemeral
                    && thread.attached_to_thread_id.is_none(),
                "Cloud did not return an independent fork of {parent}."
            );
        }
        let load = Self::load_cloud_history(
            self.request_view(),
            response,
            scoped,
            config,
            local_settings.clone(),
            scope,
        );
        if visible {
            // Keep subscription order, then let paging progress independently of the input loop.
            AbortOnDropHandle::new(tokio::spawn(load)).await?
        } else {
            load.await
        }
    }

    async fn load_cloud_history(
        mut history: Self,
        mut response: ThreadResumeResponse,
        scoped: codex_app_server_client::CloudRequestHandle,
        config: Config,
        local_settings: crate::local_settings::LocalSettings,
        scope: HistoryHydrationScope<'static>,
    ) -> Result<PreparedNavigation> {
        history.request_handle = AppServerRequestHandle::Cloud(scoped.clone());
        history
            .hydrate_initial_thread_history(
                &mut response.thread,
                response.turns_backwards_cursor.clone(),
                response.items_backwards_cursor.clone(),
                Some(&config),
                Some(&local_settings),
                scope,
            )
            .await?;
        let started = started_thread_from_resume_response(
            response,
            &local_settings,
            ThreadSettingsOwner::Server,
            /*cwd_convention*/ None,
        )
        .await?;
        Ok(PreparedNavigation::Cloud(Box::new(
            PreparedCloudNavigation {
                metadata: history.take_attachment_metadata(started.session.thread_id),
                started,
                scoped,
            },
        )))
    }

    pub(crate) async fn commit_cloud_navigation(
        &mut self,
        candidate: PreparedCloudNavigation,
    ) -> Result<NavigationResume> {
        let PreparedCloudNavigation {
            mut started,
            scoped,
            metadata: super::AttachmentMetadata { pagination, .. },
        } = candidate;
        let thread_id = started.session.thread_id;
        let continuous = scoped.commit_prepared_resume().await.map_err(|err| {
            bootstrap_request_error("thread/resume failed during TUI bootstrap", err)
        })?;
        self.unread_revisions.remove(&thread_id);
        if let Some(pagination) = pagination {
            self.history_pagination.insert(thread_id, pagination);
        }
        if self.task_tools_available(thread_id) {
            self.remember_task_tool_thread(thread_id);
            started.task_tools_available = true;
        }
        Ok(NavigationResume {
            thread: started,
            replaced_stream: !continuous,
        })
    }

    pub(crate) async fn resume_thread_with_permission_overrides(
        &mut self,
        local_settings: &crate::local_settings::LocalSettings,
        config: Config,
        thread_id: ThreadId,
        model_settings: ResumeModelSettings,
        permission_overrides: crate::resume_permissions::ResumePermissions,
    ) -> Result<AppServerStartedThread> {
        if self.thread_params_mode().settings_owner() == ThreadSettingsOwner::Client {
            self.thread_tool_transport()
                .check_namespace(&self.request_handle, &config.cwd)
                .await?;
        }
        let mut launch = super::LaunchOverrides::for_session(&config, self.thread_params_mode());
        let model = match &model_settings {
            ResumeModelSettings::Launch { model, .. } => model.as_deref(),
            ResumeModelSettings::RestoreFromThread
            | ResumeModelSettings::Navigate
            | ResumeModelSettings::PreserveExistingThread
            | ResumeModelSettings::Reconnect
            | ResumeModelSettings::PreserveSideConversation => None,
        };
        // A catalog default or Fast opt-out here would suppress restoration of the saved tier.
        launch.service_tier = super::launch_overrides::launch_tier(&config.config_layer_stack)
            .and_then(|tier| {
                self.request_service_tier(Some(&tier), model, &config, local_settings)
            });
        let mut params = thread_resume_params_from_config(
            launch,
            config.clone(),
            thread_id,
            self.thread_params_mode(),
            self.remote_cwd_override.as_deref(),
            model_settings.clone(),
            permission_overrides,
        );
        if self.thread_params_mode().settings_owner() == ThreadSettingsOwner::Client
            && matches!(model_settings, ResumeModelSettings::Launch { .. })
        {
            params.model_provider = self.explicit_model_provider(&config);
        }
        let expected_provider = if self.has_daemon_provider_override() {
            params.model_provider.clone()
        } else {
            None
        };
        if self.thread_params_mode().settings_owner() == ThreadSettingsOwner::Client {
            self.thread_tool_transport()
                .configure_mcp(&mut params.config, Some(thread_id));
        }
        let paginated = self.history_support == ThreadHistorySupport::Paginated;
        let cached_legacy = paginated
            && self
                .history_pagination
                .get(&thread_id)
                .is_some_and(|state| state.history_mode == ThreadHistoryMode::Legacy);
        // Hold the maintenance lock through a full legacy resume to prevent migration.
        let mut rollout_maintenance_guard = if cached_legacy && self.uses_embedded_app_server() {
            codex_rollout::try_acquire_rollout_maintenance_lock(config.codex_home.as_path())
                .ok()
                .flatten()
        } else {
            None
        };
        // Capture the receipt before the resume-time history boundary. Later results are delivered live.
        self.unread_revisions.remove(&thread_id);
        let metadata = Box::pin(self.thread_read(thread_id, /*include_turns*/ false))
            .await
            .ok();
        // Launch search is absent from the saved thread. Restore it on cold
        // reconnects and side-chat reopens, leaving other attachments untouched.
        if matches!(
            model_settings,
            ResumeModelSettings::Reconnect | ResumeModelSettings::PreserveSideConversation
        ) && self.thread_params_mode() == ThreadParamsMode::Embedded
            && !self.uses_embedded_app_server()
            && metadata
                .as_ref()
                .is_some_and(|thread| thread.status == ThreadStatus::NotLoaded)
            && let Some(layer) = config
                .config_layer_stack
                .layers_high_to_low()
                .find(|layer| layer.config.get("web_search").is_some())
            && layer.name == ConfigLayerSource::SessionFlags
            && layer.config["web_search"].as_str() == Some("live")
        {
            params
                .config
                .get_or_insert_default()
                .insert("web_search".into(), "live".into());
        }
        // A fresh load applies managed rules. A loaded thread's sandbox summary
        // cannot confirm its proxy rules or filesystem restrictions.
        if permission_overrides.confirm_preset
            && metadata
                .as_ref()
                .is_none_or(|thread| thread.status != ThreadStatus::NotLoaded)
        {
            if config.managed_network_requirements_enabled() {
                color_eyre::eyre::bail!(
                    "Cannot verify managed network restrictions for --approve-for-me. Unload the conversation and retry."
                );
            }
            let profile = config.permissions.permission_profile();
            if profile.to_legacy_sandbox_policy_template().is_err() {
                // Account for metadata protections on fixed writable roots.
                let policy = profile.to_legacy_sandbox_policy(config.cwd.as_path())?;
                if profile.file_system_sandbox_policy()
                    != codex_protocol::permissions::FileSystemSandboxPolicy::from(&policy)
                {
                    color_eyre::eyre::bail!(
                        "Cannot verify sandbox restrictions for --approve-for-me."
                    );
                }
            }
        }
        let known_legacy = cached_legacy
            && (!self.uses_embedded_app_server()
                || (rollout_maintenance_guard.is_some()
                    && metadata
                        .is_some_and(|thread| thread.history_mode == ThreadHistoryMode::Legacy)));
        params.exclude_turns = paginated && !known_legacy;
        if params.exclude_turns {
            rollout_maintenance_guard = None;
        }
        let request_id = self.next_request_id();
        let exclude_turns = params.exclude_turns;
        // A failed background resume may still be releasing this connection's subscription.
        let mut subscribed = self.resume_locks.for_thread(thread_id).lock_owned().await;
        let resume_response = self
            .request_handle
            .request_typed(ClientRequest::ThreadResume {
                request_id,
                params: params.clone(),
            })
            .await;
        drop(rollout_maintenance_guard);
        let mut response: ThreadResumeResponse = match resume_response {
            Ok(response) => response,
            Err(TypedRequestError::Server { source, .. })
                if params.exclude_turns && is_history_pagination_unsupported(&source) =>
            {
                self.history_support = ThreadHistorySupport::LegacyOnly;
                params.exclude_turns = false;
                let request_id = self.next_request_id();
                self.request_handle
                    .request_typed(ClientRequest::ThreadResume { request_id, params })
                    .await
                    .map_err(|err| {
                        bootstrap_request_error("thread/resume failed during TUI bootstrap", err)
                    })?
            }
            Err(err) => {
                return Err(bootstrap_request_error(
                    "thread/resume failed during TUI bootstrap",
                    err,
                ));
            }
        };
        // The server subscribed this connection even if we reject the payload.
        if !self.preparing_saved_chat {
            *subscribed = ResumeClaim::Foreground;
        } else if *subscribed == ResumeClaim::Unclaimed {
            *subscribed = ResumeClaim::SavedChat;
        }
        if let Some(subscribed) = &mut self.attachment_subscribed {
            *subscribed = true;
        }
        Self::validate_thread_response(&response.thread, thread_id)?;
        if model_settings == ResumeModelSettings::Navigate
            && self.thread_params_mode() == ThreadParamsMode::Remote
            && let Some(path) = self.remote_cwd_override()
        {
            let path = path.to_string_lossy().into_owned();
            let requested =
                crate::config_update::resolve_remote_cwd(&self.request_handle, path).await?;
            let saved = super::decode_thread_cwd(&response.cwd, self.path_convention())?;
            if crate::config_update::directory_spelling(requested)
                != crate::config_update::directory_spelling(saved)
            {
                color_eyre::eyre::bail!(
                    "The resumed conversation is outside the requested directory."
                );
            }
        }
        // A shared daemon may already have a subscriber on this thread and ignore
        // resume overrides. Check before changing its permissions or releasing a prompt.
        let check_provider = |response: &ThreadResumeResponse| -> Result<()> {
            if let Some(expected) = expected_provider.as_deref()
                && response.model_provider != expected
            {
                color_eyre::eyre::bail!(
                    "Cannot resume this conversation with provider '{expected}': the background server is using '{}'. Close the other session and retry, or start a new conversation.",
                    response.model_provider
                );
            }
            Ok(())
        };
        check_provider(&response)?;
        if permission_overrides.confirm_preset
            && let Some(settings) =
                crate::resume_permissions::initial_resume_update(&config, &response)?
        {
            // A loaded thread ignores resume overrides. Read back the effective
            // settings after the update, before releasing the initial prompt.
            if !self.thread_settings_update(settings).await? {
                color_eyre::eyre::bail!(
                    "The server cannot apply --approve-for-me to this conversation."
                );
            }
            let request_id = self.next_request_id();
            response = self
                .request_handle
                .request_typed(ClientRequest::ThreadResume {
                    request_id,
                    params: ThreadResumeParams {
                        thread_id: thread_id.to_string(),
                        exclude_turns: exclude_turns
                            && self.history_support == ThreadHistorySupport::Paginated,
                        ..Default::default()
                    },
                })
                .await?;
            Self::validate_thread_response(&response.thread, thread_id)?;
            check_provider(&response)?;
            if crate::resume_permissions::initial_resume_update(&config, &response)?.is_some() {
                color_eyre::eyre::bail!(
                    "The server did not confirm the requested permissions for --approve-for-me."
                );
            }
        }
        self.finish_thread_resume(
            local_settings,
            &config,
            thread_id,
            response,
            HistoryHydrationScope::Initial,
        )
        .await
    }

    pub(crate) async fn finish_thread_resume(
        &mut self,
        local_settings: &crate::local_settings::LocalSettings,
        config: &Config,
        thread_id: ThreadId,
        mut response: ThreadResumeResponse,
        scope: HistoryHydrationScope<'_>,
    ) -> Result<AppServerStartedThread> {
        Self::validate_thread_response(&response.thread, thread_id)?;
        self.hydrate_initial_thread_history(
            &mut response.thread,
            response.turns_backwards_cursor.clone(),
            response.items_backwards_cursor.clone(),
            Some(config),
            Some(local_settings),
            scope,
        )
        .await?;
        self.restore_saved_chat_title(config.codex_home.as_path(), thread_id, &mut response.thread)
            .await;
        let fork_parent_title = self
            .fork_parent_title_from_app_server(response.thread.forked_from_id.as_deref())
            .await;
        let owner = self.thread_params_mode().settings_owner();
        let convention = self.path_convention();
        let mut started =
            started_thread_from_resume_response(response, local_settings, owner, convention)
                .await?;
        started.session.fork_parent_title = fork_parent_title;
        if self.task_tools_available(thread_id) {
            self.remember_task_tool_thread(thread_id);
            started.task_tools_available = true;
        }
        Ok(started)
    }
}

#[cfg(test)]
#[path = "rollout_history_tests.rs"]
mod tests;
