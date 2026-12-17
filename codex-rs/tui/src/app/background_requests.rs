//! Background app-server requests launched by the TUI app.
//!
//! This module owns fire-and-forget fetch/write helpers for MCP inventory, skills, plugins, rate
//! limits, add-credit nudges, and feedback uploads. Results are routed back through `AppEvent` so
//! the main event loop remains single-threaded.

use super::feedback_upload::deliver_feedback;
use super::plugin_mentions::fetch_plugin_mentions;
use super::*;
use crate::app_event::ConnectorsSnapshot;
use crate::app_event::FeedbackConsent;
use crate::app_event::FeedbackDestination;
use crate::app_event::FeedbackReceipt;
use crate::app_event::FeedbackShareTarget;
use crate::app_event::RateLimitReadError;
use crate::app_info::app_info_from_api;
use crate::chatwidget::ThreadUsageOutcome;
use crate::config_update::format_config_error;
use codex_app_server_protocol::AppsListParams;
use codex_app_server_protocol::AppsListResponse;
use codex_app_server_protocol::ConsumeAccountRateLimitResetCreditParams;
use codex_app_server_protocol::ConsumeAccountRateLimitResetCreditResponse;
use codex_app_server_protocol::GetAccountRateLimitsParams;
use codex_app_server_protocol::GetAccountTokenUsageParams;
use codex_app_server_protocol::GetAccountTokenUsageResponse;
use codex_app_server_protocol::MarketplaceAddParams;
use codex_app_server_protocol::MarketplaceAddResponse;
use codex_app_server_protocol::MarketplaceRemoveParams;
use codex_app_server_protocol::MarketplaceRemoveResponse;
use codex_app_server_protocol::MarketplaceUpgradeParams;
use codex_app_server_protocol::MarketplaceUpgradeResponse;
use codex_app_server_protocol::McpServerOauthLoginParams;
use codex_app_server_protocol::RequestId;

use crate::hooks_rpc::HooksListTarget;
use crate::hooks_rpc::fetch_hooks_list;
use crate::hooks_rpc::write_hook_trust;
use crate::hooks_rpc::write_hook_trusts;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(super) const THREAD_USAGE_FETCH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(/*secs*/ 65);
const RATE_LIMIT_RESET_REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(/*secs*/ 15);
const WORKSPACE_HEADLINE_FETCH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(/*millis*/ 2000);

impl App {
    pub(super) fn start_mcp_login(
        &self,
        app_server: &AppServerSession,
        request_id: String,
        name: String,
        environment_id: Option<String>,
        thread_id: ThreadId,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = request_handle
                .request_typed(ClientRequest::McpServerOauthLogin {
                    request_id: RequestId::String(request_id.clone()),
                    params: McpServerOauthLoginParams {
                        environment_id,
                        name,
                        thread_id: Some(thread_id.to_string()),
                        client_registration: None,
                        scopes: None,
                        timeout_secs: None,
                    },
                })
                .await
                .map_err(|error| error.to_string());
            app_event_tx.send(AppEvent::McpLoginStarted { request_id, result });
        });
    }

    pub(super) fn fetch_mcp_inventory(
        &mut self,
        app_server: &AppServerSession,
        detail: McpServerStatusDetail,
        thread_id: Option<ThreadId>,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        let request_thread_id = self.mcp_inventory_request_thread_id(thread_id);
        tokio::spawn(async move {
            let result = fetch_all_mcp_server_statuses(request_handle, detail, request_thread_id)
                .await
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::McpInventoryLoaded {
                result,
                detail,
                thread_id,
            });
        });
    }

    pub(super) fn fetch_mcp_server_names(
        &self,
        app_server: &AppServerSession,
        request_id: Uuid,
        environment_id: Option<String>,
    ) {
        let tx = self.chat_widget.event_sender().clone();
        // A login always targets the active session. Never fall back to global inventory.
        let Some(thread) = self.mcp_inventory_request_thread_id(self.chat_widget.thread_id())
        else {
            tx.send(AppEvent::McpServerNamesLoaded {
                request_id,
                names: None,
            });
            return;
        };
        let handle = app_server.request_handle();
        let tui_tools = matches!(
            app_server.thread_tool_transport(),
            crate::dynamic_tools_mcp::ThreadToolTransport::Mcp(_)
        );
        tokio::spawn(async move {
            let names = fetch_all_mcp_server_statuses(
                handle,
                McpServerStatusDetail::ToolsAndAuthOnly,
                Some(thread),
            )
            .await
            .ok()
            .map(|rows| {
                let mut names: Vec<_> = rows
                    .into_iter()
                    .filter(|row| environment_id.is_none() || row.environment_id == environment_id)
                    .filter(|row| {
                        !tui_tools
                            || row.environment_id.is_some()
                            || row.name != crate::dynamic_tools::NAMESPACE
                    })
                    .map(|row| row.name)
                    .filter(|name| !name.trim().is_empty() && !name.contains(char::is_control))
                    .collect();
                names.sort_unstable();
                names.dedup();
                names
            });
            tx.send(AppEvent::McpServerNamesLoaded { request_id, names });
        });
    }

    fn mcp_inventory_request_thread_id(&self, thread_id: Option<ThreadId>) -> Option<ThreadId> {
        thread_id.filter(|thread_id| {
            self.active_thread_id() == Some(*thread_id)
                && self
                    .agents()
                    .get(thread_id)
                    .is_none_or(|entry| !entry.is_closed)
        })
    }

    /// A displayed transcript can outlive the server thread that supplied its provider.
    fn live_rate_limit_thread_id(&self) -> Option<ThreadId> {
        self.active_thread_id().filter(|&id| {
            self.chat_widget.thread_id() == Some(id)
                && !self.should_attach_live_thread_for_selection(id)
        })
    }

    pub(super) fn rate_limit_source(&self) -> Option<RateLimitSource> {
        self.chat_widget
            .rate_limit_source()
            .filter(|source| match source {
                RateLimitSource::Account => true,
                RateLimitSource::Provider { thread_id, .. } => {
                    self.live_rate_limit_thread_id() == Some(*thread_id)
                }
            })
    }

    pub(super) fn rate_limit_poll_deadline(&self) -> Option<std::time::Instant> {
        let source = self.rate_limit_source()?;
        self.rate_limit_refresh_state
            .poll_deadline(self.chat_widget.rate_limit_refresh_interval(&source))
    }

    /// Spawns a background task to fetch rate limits and deliver the
    /// result as a `RateLimitsLoaded` event.
    ///
    /// Recovery requests are coalesced and bounded by the reset-request timeout. The origin
    /// also identifies command-specific completion work, such as finalizing a `/status` card,
    /// without confusing sparse inference notifications with authoritative usage responses.
    pub(crate) fn refresh_rate_limits(
        &mut self,
        app_server: &AppServerSession,
        origin: RateLimitRefreshOrigin,
    ) {
        let active_source = self.rate_limit_source();
        let account_selected = active_source == Some(RateLimitSource::Account);
        let source = match origin {
            // Reset credits and recovery always belong to the signed-in account.
            RateLimitRefreshOrigin::StartupPrefetch { .. }
            | RateLimitRefreshOrigin::UsageMenu { .. }
            | RateLimitRefreshOrigin::ResetPicker { .. }
            | RateLimitRefreshOrigin::ResetConsume { .. }
            | RateLimitRefreshOrigin::Recovery => Some(RateLimitSource::Account),
            RateLimitRefreshOrigin::Periodic | RateLimitRefreshOrigin::StatusCommand { .. } => {
                active_source
            }
        };
        let Some(source) = source else {
            if let RateLimitRefreshOrigin::StatusCommand { request_id } = origin {
                self.chat_widget
                    .finish_status_rate_limit_refresh(request_id, Vec::new());
            }
            return;
        };
        if matches!(
            origin,
            RateLimitRefreshOrigin::Recovery | RateLimitRefreshOrigin::ResetConsume { .. }
        ) {
            self.chat_widget.invalidate_ordinary_usage_recovery();
            self.chat_widget.hold_rate_limit_recovery();
        }
        let Some((request_id, hard_stop_generation)) = self
            .rate_limit_refresh_state
            .start(origin, &mut self.rate_limit_hard_stop_generation)
        else {
            return;
        };
        let thread_id = match &source {
            RateLimitSource::Provider { thread_id, .. } => Some(*thread_id),
            RateLimitSource::Account => {
                self.chat_widget.start_usage_notice_read(request_id);
                // A live first-party override can select ChatGPT even when the default is a gateway.
                self.live_rate_limit_thread_id()
                    .filter(|_| account_selected)
            }
        };
        let params = GetAccountRateLimitsParams {
            thread_id: thread_id.map(|id| id.to_string()),
            supports_luna_reserve: true,
            exclude_reset_credit_details: origin == RateLimitRefreshOrigin::Periodic,
        };
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let request = fetch_account_rate_limits(request_handle, params, &source);
            let result = match origin {
                RateLimitRefreshOrigin::Recovery
                | RateLimitRefreshOrigin::Periodic
                | RateLimitRefreshOrigin::ResetConsume { .. }
                | RateLimitRefreshOrigin::ResetPicker { .. } => {
                    tokio::time::timeout(RATE_LIMIT_RESET_REQUEST_TIMEOUT, request)
                        .await
                        .unwrap_or_else(|_| {
                            Err(RateLimitReadError::Failed(
                                "account/rateLimits/read timed out in TUI".into(),
                            ))
                        })
                }
                RateLimitRefreshOrigin::StartupPrefetch { .. }
                | RateLimitRefreshOrigin::StatusCommand { .. }
                | RateLimitRefreshOrigin::UsageMenu { .. } => request.await,
            };
            app_event_tx.send(AppEvent::RateLimitsLoaded {
                request_id,
                origin,
                hard_stop_generation,
                source,
                result,
            });
        });
    }

    pub(super) fn refresh_thread_usage(
        &mut self,
        app_server: &AppServerSession,
        thread_id: ThreadId,
        request_id: Uuid,
    ) {
        if !self
            .chat_widget
            .is_pending_thread_usage(thread_id, request_id)
        {
            return;
        }
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(
                THREAD_USAGE_FETCH_TIMEOUT,
                fetch_thread_usage(request_handle, thread_id),
            )
            .await
            .map_err(|_| "thread usage request timed out in TUI".to_string())
            .and_then(|result| result.map_err(|err| err.to_string()));
            app_event_tx.send(AppEvent::ThreadUsageLoaded {
                thread_id,
                request_id,
                result,
            });
        });
    }

    pub(super) fn consume_rate_limit_reset_credit(
        &mut self,
        app_server: &AppServerSession,
        request_id: u64,
        idempotency_key: String,
        credit_id: Option<String>,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(
                RATE_LIMIT_RESET_REQUEST_TIMEOUT,
                consume_rate_limit_reset_credit_request(
                    request_handle,
                    idempotency_key.clone(),
                    credit_id.clone(),
                ),
            )
            .await
            .map_err(|_| "account/rateLimitResetCredit/consume timed out in TUI".to_string())
            .and_then(|result| result.map_err(|err| err.to_string()));
            app_event_tx.send(AppEvent::RateLimitResetCreditConsumed {
                request_id,
                idempotency_key,
                credit_id,
                result,
            });
        });
    }

    pub(super) fn refresh_status_line_workspace_headline(
        &mut self,
        app_server: &AppServerSession,
        request_id: Uuid,
    ) {
        if !self.chat_widget.is_pending_workspace_headline(request_id) {
            return;
        }
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(
                WORKSPACE_HEADLINE_FETCH_TIMEOUT,
                fetch_workspace_messages(request_handle),
            )
            .await
            .map_err(|_| "account/workspaceMessages/read timed out in TUI".to_string())
            .and_then(|result| {
                result
                    .map(crate::workspace_messages::workspace_headline_from_response)
                    .map_err(|err| err.to_string())
            });
            app_event_tx.send(AppEvent::StatusLineWorkspaceHeadlineUpdated { request_id, result });
        });
    }

    pub(super) fn send_add_credits_nudge_email(
        &mut self,
        app_server: &AppServerSession,
        request_id: Uuid,
        credit_type: AddCreditsNudgeCreditType,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = send_add_credits_nudge_email(request_handle, credit_type)
                .await
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::AddCreditsNudgeEmailFinished { request_id, result });
        });
    }

    /// Starts the initial skills refresh without delaying the first interactive frame.
    ///
    /// Startup only needs skill metadata to populate skill mentions and the skills UI; the prompt can be
    /// rendered before that metadata arrives. The result is routed through the normal app event queue so
    /// the same response handler updates the chat widget and emits invalid `SKILL.md` warnings once the
    /// app-server RPC finishes. User-initiated skills refreshes still use the blocking app command path so
    /// callers that explicitly asked for fresh skill state do not race ahead of their own refresh.
    pub(super) fn refresh_startup_skills(&mut self, app_server: &AppServerSession) {
        if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud {
            self.skill_load_warnings.startup_complete = true;
            if self.pending_startup_thread_start {
                self.refresh_cloud_account_skills(app_server);
            }
            return;
        }
        // A remote session refreshes its skills when thread/start supplies its cwd.
        if app_server.thread_params_mode() == crate::ThreadParamsMode::Remote
            && self.chat_widget.thread_id().is_none()
        {
            self.skill_load_warnings.startup_complete = true;
            return;
        }
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        let cwd = self.chat_widget.session_cwd().clone();
        tokio::spawn(async move {
            let request_id = RequestId::String(format!("startup-skills-list-{}", Uuid::new_v4()));
            let result = fetch_skills_list(
                request_handle,
                request_id,
                SkillsListParams {
                    cwds: vec![cwd.to_path_buf()],
                    force_reload: true,
                },
            )
            .await
            .map_err(|err| format!("{err:#}"));
            app_event_tx.send(AppEvent::SkillsListLoaded { cwd, result });
        });
    }

    pub(super) fn refresh_cloud_account_skills(&mut self, app_server: &AppServerSession) {
        let backend = app_server.backend_id();
        let Some(request_id) = self.backend_registry.begin_skill_lookup(backend) else {
            return;
        };
        let request_handle = app_server.request_handle();
        let app_event_tx = self.backend_completion_sender(backend);
        tokio::spawn(async move {
            // Bound credential reads as well as HTTP so later editors can retry.
            let timeout = std::time::Duration::from_secs(/*secs*/ 60);
            let result = tokio::time::timeout(timeout, request_handle.cloud_account_skills())
                .await
                .map_err(|_| "Cloud skill discovery timed out".to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            app_event_tx.send(AppEvent::CloudAccountSkillsLoaded {
                backend,
                request_id,
                result,
            });
        });
    }

    pub(super) fn fetch_connectors_list(
        &mut self,
        app_server: &AppServerSession,
        force_refetch: bool,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        let thread_id = self.current_displayed_thread_id();
        let cwd = self.chat_widget.config_ref().cwd.to_path_buf();
        let generation = self.chat_widget.connector_scope_generation();
        tokio::spawn(async move {
            let result = fetch_connectors_list(
                request_handle,
                force_refetch,
                thread_id.map(|thread_id| thread_id.to_string()),
            )
            .await
            .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::ConnectorsLoaded {
                thread_id,
                cwd,
                generation,
                result,
                is_final: true,
            });
        });
    }

    pub(super) fn fetch_plugins_list(&mut self, app_server: &AppServerSession, cwd: PathBuf) {
        let generation = self.chat_widget.plugin_account_generation;
        self.chat_widget.on_plugins_list_fetch_started(cwd.clone());
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        let plugin_sharing_enabled = self.config.features.enabled(Feature::PluginSharing);
        let remote_plugin_enabled = self.config.features.enabled(Feature::RemotePlugin);
        tokio::spawn(async move {
            let result = fetch_plugins_list(request_handle.clone(), cwd.clone())
                .await
                .map_err(|err| err.to_string());
            let should_fetch_additional_remote_sections = result.is_ok();
            app_event_tx.send(AppEvent::PluginsLoaded {
                generation,
                cwd: cwd.clone(),
                result,
            });
            if should_fetch_additional_remote_sections {
                let (marketplaces, section_errors) = fetch_additional_plugin_remote_sections(
                    request_handle,
                    cwd.clone(),
                    plugin_sharing_enabled,
                    remote_plugin_enabled,
                )
                .await;
                app_event_tx.send(AppEvent::PluginRemoteSectionsLoaded {
                    generation,
                    cwd,
                    marketplaces,
                    section_errors,
                });
            }
        });
    }

    pub(super) fn fetch_hooks_list(
        &mut self,
        app_server: &AppServerSession,
        target: HooksListTarget,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        tokio::spawn(async move {
            let result = fetch_hooks_list(request_handle, &target)
                .await
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::HooksLoaded { target, result });
        });
    }

    pub(super) fn fetch_plugin_detail(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        params: PluginReadParams,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        tokio::spawn(async move {
            let result = fetch_plugin_detail(request_handle, params)
                .await
                .map_err(|err| err.to_string());
            app_event_tx.send(AppEvent::PluginDetailLoaded { cwd, result });
        });
    }

    pub(super) fn fetch_marketplace_add(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        source: String,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let source_for_event = source.clone();
            let result = fetch_marketplace_add(request_handle, cwd, source)
                .await
                .map_err(|err| format!("Failed to add marketplace: {err}"));
            app_event_tx.send(AppEvent::MarketplaceAddLoaded {
                owner,
                cwd: cwd_for_event,
                source: source_for_event,
                result,
            });
        });
    }

    pub(super) fn fetch_marketplace_remove(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        marketplace_name: String,
        marketplace_display_name: String,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let marketplace_name_for_event = marketplace_name.clone();
            let result = fetch_marketplace_remove(request_handle, marketplace_name)
                .await
                .map_err(|err| format!("Failed to remove marketplace: {err}"));
            app_event_tx.send(AppEvent::MarketplaceRemoveLoaded {
                owner,
                cwd: cwd_for_event,
                marketplace_name: marketplace_name_for_event,
                marketplace_display_name,
                result,
            });
        });
    }

    pub(super) fn fetch_marketplace_upgrade(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        marketplace_name: Option<String>,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let result = fetch_marketplace_upgrade(request_handle, marketplace_name)
                .await
                .map_err(|err| format!("Failed to upgrade marketplace: {err}"));
            app_event_tx.send(AppEvent::MarketplaceUpgradeLoaded {
                owner,
                cwd: cwd_for_event,
                result,
            });
        });
    }

    pub(super) fn fetch_plugin_install(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        location: PluginLocation,
        plugin_name: String,
        plugin_display_name: String,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let location_for_event = location.clone();
            let plugin_name_for_event = plugin_name.clone();
            let result = fetch_plugin_install(request_handle, location, plugin_name)
                .await
                .map_err(|err| format!("Failed to install plugin: {err}"));
            app_event_tx.send(AppEvent::PluginInstallLoaded {
                owner,
                cwd: cwd_for_event,
                location: location_for_event,
                plugin_name: plugin_name_for_event,
                plugin_display_name,
                result,
            });
        });
    }

    pub(super) fn fetch_plugin_uninstall(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        plugin_id: String,
        plugin_display_name: String,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let plugin_id_for_event = plugin_id.clone();
            let result = fetch_plugin_uninstall(request_handle, plugin_id)
                .await
                .map_err(|err| format!("Failed to uninstall plugin: {err}"));
            app_event_tx.send(AppEvent::PluginUninstallLoaded {
                owner,
                cwd: cwd_for_event,
                plugin_id: plugin_id_for_event,
                plugin_display_name,
                result,
            });
        });
    }

    pub(super) fn set_plugin_enabled(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        plugin_id: String,
        enabled: bool,
    ) {
        if let Some(queued_enabled) = self.pending_plugin_enabled_writes.get_mut(&plugin_id) {
            *queued_enabled = Some(enabled);
            return;
        }

        self.pending_plugin_enabled_writes
            .insert(plugin_id.clone(), None);
        self.spawn_plugin_enabled_write(app_server, cwd, plugin_id, enabled);
    }

    pub(super) fn spawn_plugin_enabled_write(
        &mut self,
        app_server: &AppServerSession,
        cwd: PathBuf,
        plugin_id: String,
        enabled: bool,
    ) {
        let owner = app_server.backend_id();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let cwd_for_event = cwd.clone();
            let plugin_id_for_event = plugin_id.clone();
            let result = write_plugin_enabled(request_handle, plugin_id, enabled)
                .await
                .map(|_| ())
                .map_err(|err| format!("Failed to update plugin config: {err}"));
            app_event_tx.send(AppEvent::PluginEnabledSet {
                owner,
                cwd: cwd_for_event,
                plugin_id: plugin_id_for_event,
                enabled,
                result,
            });
        });
    }

    pub(super) fn set_hook_enabled(
        &mut self,
        app_server: &AppServerSession,
        key: String,
        enabled: bool,
    ) {
        if let Some(queued_enabled) = self.pending_hook_enabled_writes.get_mut(&key) {
            *queued_enabled = Some(enabled);
            return;
        }

        self.pending_hook_enabled_writes.insert(key.clone(), None);
        self.spawn_hook_enabled_write(app_server, key, enabled);
    }

    pub(super) fn spawn_hook_enabled_write(
        &mut self,
        app_server: &AppServerSession,
        key: String,
        enabled: bool,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let key_for_event = key.clone();
            let result = write_hook_enabled(request_handle, key, enabled)
                .await
                .map(|_| ())
                .map_err(|err| {
                    format!(
                        "Failed to update hook config: {}",
                        format_config_error(&err)
                    )
                });
            app_event_tx.send(AppEvent::HookEnabledSet {
                key: key_for_event,
                enabled,
                result,
            });
        });
    }

    pub(super) fn trust_hook(
        &mut self,
        app_server: &AppServerSession,
        key: String,
        current_hash: String,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = write_hook_trust(request_handle, key, current_hash)
                .await
                .map(|_| ())
                .map_err(|err| format!("Failed to trust hook: {}", format_config_error(&err)));
            app_event_tx.send(AppEvent::HookTrusted { result });
        });
    }

    pub(super) fn trust_hooks(
        &mut self,
        app_server: &AppServerSession,
        updates: Vec<HookTrustUpdate>,
    ) {
        let request_handle = app_server.request_handle();
        let app_event_tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let result = write_hook_trusts(request_handle, updates)
                .await
                .map(|_| ())
                .map_err(|err| format!("Failed to trust hooks: {}", format_config_error(&err)));
            app_event_tx.send(AppEvent::HookTrusted { result });
        });
    }

    pub(super) fn refresh_plugin_mentions(&mut self, app_server: &AppServerSession) {
        let request_id = Uuid::new_v4();
        self.chat_widget.pending_plugin_mentions_refresh = Some(request_id);
        let cwd = self.config.cwd.to_path_buf();
        let request_handle = app_server.request_handle();
        let app_event_tx = self.chat_widget.event_sender().clone();
        let generation = self.chat_widget.plugin_account_generation;
        let backend = app_server.backend_id();
        let mode = app_server.thread_params_mode();
        if !self.config.features.enabled(Feature::Plugins) {
            app_event_tx.send(AppEvent::PluginMentionsLoaded {
                generation,
                backend,
                request_id,
                cwd,
                result: Ok(None),
            });
            return;
        }

        let account_tx = (mode == crate::ThreadParamsMode::Cloud)
            .then(|| self.backend_completion_sender(backend));
        tokio::spawn(async move {
            let result = fetch_plugin_mentions(request_handle, request_id, cwd.clone(), mode)
                .await
                .map(Some);
            if let Some(tx) = account_tx
                && result
                    .as_ref()
                    .is_err_and(ChatWidget::cloud_sign_in_changed)
            {
                tx.send(AppEvent::CloudAccountAccessLost { backend });
            }
            app_event_tx.send(AppEvent::PluginMentionsLoaded {
                generation,
                backend,
                request_id,
                cwd,
                result,
            });
        });
    }

    pub(super) async fn feedback_share_target(
        &self,
        app_server: &AppServerSession,
    ) -> Option<FeedbackShareTarget> {
        let chat = &self.chat_widget;
        let config = chat.config_ref();
        if !config.feedback_enabled
            || chat.has_pending_submission()
            || !chat.has_chatgpt_account()
            || config.model_provider_id != codex_model_provider_info::OPENAI_PROVIDER_ID
            || !config.model_provider.supports_codex_backend_routes()
            || config.features.enabled(Feature::RuntimeAgentInstances)
            || app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
        {
            return None;
        }
        let thread_id = chat.thread_id()?;
        let channel = self.threads.thread_event_channels.get(&thread_id)?;
        let turn_id = channel
            .store
            .lock()
            .await
            .feedback_turn_id(chat.last_turn_id())?
            .to_owned();
        Uuid::parse_str(&turn_id).ok()?;
        let (user_id, chatgpt_account_id) = app_server.chatgpt_identity.clone()?;
        Some(FeedbackShareTarget {
            thread_id,
            turn_id,
            share: codex_app_server_protocol::FeedbackModelRequestShare {
                user_id,
                chatgpt_account_id,
            },
        })
    }

    pub(super) fn submit_feedback(
        &mut self,
        app_server: &AppServerSession,
        category: FeedbackCategory,
        reason: Option<String>,
        turn_id: Option<String>,
        consent: FeedbackConsent,
        destination: FeedbackDestination,
    ) {
        if destination == FeedbackDestination::LocalZip && app_server.uses_remote_workspace() {
            self.chat_widget.add_info_message(
                "Saving a feedback ZIP requires a local app server.".to_string(),
                /*hint*/ None,
            );
            return;
        }
        let origin_thread_id = self.chat_widget.thread_id();
        let cloud = app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud;
        let mut consent_matches = match consent {
            FeedbackConsent::CloudHistory(id) => {
                cloud
                    && origin_thread_id == Some(id)
                    && self.chat_widget.config_ref().feedback_enabled
            }
            FeedbackConsent::SessionLogs | FeedbackConsent::NoteOnly => !cloud,
        };
        let mut turn_id = turn_id;
        if let FeedbackDestination::OpenAi(Some(target)) = &destination {
            consent_matches &= !cloud
                && origin_thread_id == Some(target.thread_id)
                && self.chat_widget.config_ref().feedback_enabled;
            turn_id = Some(target.turn_id.clone());
        }
        if !consent_matches {
            self.chat_widget.add_error_message(
                "The thread or feedback settings changed. Reopen /feedback to send a report."
                    .into(),
            );
            return;
        }
        let request_handle = app_server.request_handle();
        let params = build_feedback_params(
            origin_thread_id,
            self.chat_widget.rollout_path(),
            category,
            reason,
            turn_id,
            consent,
            &destination,
        );
        let include_logs = params.include_logs;
        if let FeedbackConsent::CloudHistory(id) = consent {
            // Cloud collects saved history itself. Never stage client diagnostics.
            let key = app_server.backend_id().thread(id);
            let audience = self.feedback_audience;
            let tx = self.saved_openings.tx.clone();
            tokio::spawn(async move {
                let result = super::feedback_upload::upload_feedback(
                    &request_handle,
                    params,
                    /*share*/ None,
                )
                .await;
                let cell: Box<dyn HistoryCell> = match result {
                    Ok(report) => Box::new(crate::bottom_pane::feedback_success_cell(
                        category,
                        include_logs,
                        &id.to_string(),
                        Some(&report),
                        audience,
                    )),
                    Err(err) => Box::new(history_cell::new_error_event(format!("{err:#}"))),
                };
                tx.send(AppEvent::CloudFeedbackReady(key, cell));
            });
            return;
        }
        let app_event_tx = self.app_event_tx.clone();
        let codex_home = app_server.codex_home_path(&self.config.codex_home);
        let feedback = self.feedback.clone();
        let tui_log_dir = self.tui_log_dir.clone();
        tokio::spawn(async move {
            let result = deliver_feedback(
                request_handle,
                codex_home,
                params,
                feedback,
                tui_log_dir,
                destination,
            )
            .await
            .map_err(|err| format!("{err:#}"));
            app_event_tx.send(AppEvent::FeedbackSubmitted {
                origin_thread_id,
                category,
                include_logs,
                result,
            });
        });
    }

    /// Let queued navigation settle, then commit directly so retiring an editor
    /// cannot discard an in-flight receipt or its history insertion.
    pub(super) fn flush_cloud_feedback(
        &mut self,
        tui: &mut tui::Tui,
        has_pending_app_events: bool,
    ) {
        if !self.threads.pending_feedback.is_empty()
            && !has_pending_app_events
            && self.pending_thread_switch_resets == 0
            // A successful reconnect rebuilds the transcript. On failure the displayed
            // thread stays readable even if its subscription has been detached.
            && (self.reconnect.failed || (!self.reconnect.offline && self.active_thread_id().is_some()))
            && let Some(key) = self.thread_views.current_key()
            && let Some(cells) = self.threads.pending_feedback.remove(&key)
        {
            for cell in cells {
                self.insert_history_cell(tui, cell);
            }
        }
    }
}

impl super::thread_views::ThreadView {
    pub(super) fn handle_feedback_thread_event(&mut self, event: FeedbackThreadEvent) {
        match event.result {
            Ok(FeedbackReceipt::Uploaded { thread_id }) => {
                self.chat_widget
                    .add_to_history(crate::bottom_pane::feedback_success_cell(
                        event.category,
                        event.include_logs,
                        &thread_id,
                        /*cloud_feedback_id*/ None,
                        event.feedback_audience,
                    ))
            }
            Ok(FeedbackReceipt::Saved { path }) => {
                self.chat_widget
                    .add_to_history(history_cell::new_info_event(
                        format!("Feedback ZIP saved to {path}"),
                        /*hint*/ None,
                    ))
            }
            Err(err) => self
                .chat_widget
                .add_to_history(history_cell::new_error_event(err)),
        }
    }
}

impl App {
    pub(super) async fn enqueue_thread_feedback_event(
        &mut self,
        thread_id: ThreadId,
        event: FeedbackThreadEvent,
    ) {
        let store = self.local_thread_event_store(thread_id);
        {
            let mut guard = store.lock().await;
            guard.replay_may_have_output |= self.active_thread_id() != Some(thread_id);
            guard.push_buffered_event(ThreadBufferedEvent::FeedbackSubmission(event.clone()));
        }
        self.deliver_view_event(
            thread_id,
            &store,
            ThreadBufferedEvent::FeedbackSubmission(event),
        );
    }

    pub(super) async fn handle_feedback_submitted(
        &mut self,
        origin_thread_id: Option<ThreadId>,
        category: FeedbackCategory,
        include_logs: bool,
        result: Result<FeedbackReceipt, String>,
    ) {
        let event = FeedbackThreadEvent {
            category,
            include_logs,
            feedback_audience: self.feedback_audience,
            result,
        };
        if let Some(thread_id) = origin_thread_id {
            self.enqueue_thread_feedback_event(thread_id, event).await;
        } else {
            self.handle_feedback_thread_event(event);
        }
    }

    /// Process the completed MCP inventory fetch: clear the loading spinner, then
    /// render either the full tool/resource listing or an error into chat history.
    ///
    /// When the app-server reports zero servers, a special "empty" cell is shown
    /// instead of the full table.
    pub(super) fn handle_mcp_inventory_result(
        &mut self,
        result: Result<Vec<McpServerStatus>, String>,
        detail: McpServerStatusDetail,
        thread_id: Option<ThreadId>,
    ) {
        if thread_id.is_some() && thread_id != self.current_displayed_thread_id() {
            return;
        }

        self.chat_widget.clear_mcp_inventory_loading();
        self.clear_committed_mcp_inventory_loading();

        let statuses = match result {
            Ok(statuses) => statuses,
            Err(err) => {
                self.chat_widget
                    .add_error_message(format!("Failed to load MCP inventory: {err}"));
                return;
            }
        };

        if statuses.is_empty() {
            self.chat_widget
                .add_to_history(history_cell::empty_mcp_output());
            return;
        }

        self.chat_widget
            .add_to_history(history_cell::new_mcp_tools_output_from_statuses(
                &statuses, detail,
            ));
    }

    pub(super) fn clear_committed_mcp_inventory_loading(&mut self) {
        let Some(index) = self
            .transcript_cells
            .iter()
            .rposition(|cell| cell.as_any().is::<history_cell::McpInventoryLoadingCell>())
        else {
            return;
        };

        self.transcript_cells.remove(index);
        self.retain_native_history();
        if let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
            overlay.replace_cells(self.thread_views.current().transcript_cells.clone());
        }
    }
}

pub(super) async fn fetch_all_mcp_server_statuses(
    request_handle: AppServerRequestHandle,
    detail: McpServerStatusDetail,
    thread_id: Option<ThreadId>,
) -> Result<Vec<McpServerStatus>> {
    let mut cursor = None;
    let mut statuses = Vec::new();
    let thread_id = thread_id.map(|id| id.to_string());

    loop {
        let request_id = RequestId::String(format!("mcp-inventory-{}", Uuid::new_v4()));
        let response: ListMcpServerStatusResponse = request_handle
            .request_typed(ClientRequest::McpServerStatusList {
                request_id,
                params: ListMcpServerStatusParams {
                    connector_id: None,
                    environment_id: None,
                    cursor: cursor.clone(),
                    limit: Some(100),
                    detail: Some(detail),
                    thread_id: thread_id.clone(),
                    server_name: None,
                },
            })
            .await
            .wrap_err("mcpServerStatus/list failed in TUI")?;
        statuses.extend(response.data);
        if let Some(next_cursor) = response.next_cursor {
            cursor = Some(next_cursor);
        } else {
            break;
        }
    }

    Ok(statuses)
}

async fn fetch_account_rate_limits(
    request_handle: AppServerRequestHandle,
    params: GetAccountRateLimitsParams,
    source: &RateLimitSource,
) -> Result<GetAccountRateLimitsResponse, RateLimitReadError> {
    let request_id = RequestId::String(format!("account-rate-limits-{}", Uuid::new_v4()));
    let read = |params| {
        request_handle.request_typed::<GetAccountRateLimitsResponse>(
            ClientRequest::GetAccountRateLimits {
                request_id: request_id.clone(),
                params,
            },
        )
    };
    let response = match read(Some(params)).await {
        Err(TypedRequestError::Server { source: error, .. })
            if matches!(source, RateLimitSource::Provider { .. })
                && error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    == Some("usageUnavailable") =>
        {
            return Err(RateLimitReadError::UsageUnavailable);
        }
        // Legacy servers expect null params. Never drop threadId for a provider or a routing error.
        Err(TypedRequestError::Server { source: error, .. })
            if matches!(request_handle, AppServerRequestHandle::Remote(_))
                && matches!(source, RateLimitSource::Account)
                && matches!(error.code, -32600 | -32602)
                && error.message.contains("invalid type: map, expected unit") =>
        {
            read(None).await
        }
        result => result,
    }
    .map_err(|_| RateLimitReadError::Failed("account/rateLimits/read failed in TUI".into()))?;
    let RateLimitSource::Provider { provider_id, .. } = source else {
        return Ok(response);
    };
    // Older servers can ignore threadId and return the default ChatGPT account.
    if response.rate_limits.limit_id.as_deref() != Some(provider_id.as_str())
        || response.account_id.is_some()
        || response.rate_limits.plan_type.is_some()
        || response.rate_limits.limit_name.is_none()
        || response.rate_limits.individual_limit.is_none()
    {
        return Err(RateLimitReadError::Failed(
            "usage unavailable for this provider".into(),
        ));
    }
    Ok(response)
}

pub(super) async fn fetch_thread_usage(
    request_handle: AppServerRequestHandle,
    thread_id: ThreadId,
) -> Result<ThreadUsageOutcome> {
    let request_id = RequestId::String(format!("thread-usage-{}", Uuid::new_v4()));
    let response: GetAccountTokenUsageResponse = request_handle
        .request_typed(ClientRequest::GetAccountTokenUsage {
            request_id,
            params: Some(GetAccountTokenUsageParams {
                thread_id: Some(thread_id.to_string()),
            }),
        })
        .await
        .wrap_err("account/usage/read failed for thread usage in TUI")?;
    Ok(response
        .thread_usage
        .map(ThreadUsageOutcome::Available)
        .unwrap_or(ThreadUsageOutcome::Disabled))
}

pub(super) async fn consume_rate_limit_reset_credit_request(
    request_handle: AppServerRequestHandle,
    idempotency_key: String,
    credit_id: Option<String>,
) -> Result<ConsumeAccountRateLimitResetCreditResponse> {
    let request_id = RequestId::String(format!("consume-rate-limit-reset-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::ConsumeAccountRateLimitResetCredit {
            request_id,
            params: ConsumeAccountRateLimitResetCreditParams {
                idempotency_key,
                credit_id,
            },
        })
        .await
        .wrap_err("account/rateLimitResetCredit/consume failed in TUI")
}

pub(super) async fn fetch_workspace_messages(
    request_handle: AppServerRequestHandle,
) -> Result<codex_app_server_protocol::GetWorkspaceMessagesResponse> {
    let request_id = RequestId::String(format!("workspace-messages-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::GetWorkspaceMessages {
            request_id,
            params: None,
        })
        .await
        .wrap_err("account/workspaceMessages/read failed in TUI")
}

pub(super) async fn send_add_credits_nudge_email(
    request_handle: AppServerRequestHandle,
    credit_type: AddCreditsNudgeCreditType,
) -> Result<codex_app_server_protocol::AddCreditsNudgeEmailStatus> {
    let request_id = RequestId::String(format!("add-credits-nudge-{}", Uuid::new_v4()));
    let response: codex_app_server_protocol::SendAddCreditsNudgeEmailResponse = request_handle
        .request_typed(ClientRequest::SendAddCreditsNudgeEmail {
            request_id,
            params: SendAddCreditsNudgeEmailParams { credit_type },
        })
        .await
        .wrap_err("account/sendAddCreditsNudgeEmail failed in TUI")?;

    Ok(response.status)
}

pub(super) async fn fetch_skills_list(
    request_handle: AppServerRequestHandle,
    request_id: RequestId,
    params: SkillsListParams,
) -> Result<SkillsListResponse> {
    request_handle
        .request_typed(ClientRequest::SkillsList { request_id, params })
        .await
        .wrap_err("skills/list failed in TUI")
}

pub(super) async fn fetch_connectors_list(
    request_handle: AppServerRequestHandle,
    force_refetch: bool,
    thread_id: Option<String>,
) -> Result<ConnectorsSnapshot> {
    let request_id = RequestId::String(format!("apps-list-{}", Uuid::new_v4()));
    let response: AppsListResponse = request_handle
        .request_typed(ClientRequest::AppsList {
            request_id,
            params: AppsListParams {
                cursor: None,
                limit: None,
                thread_id,
                force_refetch,
            },
        })
        .await
        .wrap_err("app/list failed in TUI")?;
    Ok(ConnectorsSnapshot {
        connectors: response.data.into_iter().map(app_info_from_api).collect(),
    })
}

pub(super) async fn fetch_plugins_list(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
) -> Result<PluginListResponse> {
    let mut response = request_plugin_list(request_handle, cwd)
        .await
        .wrap_err("plugin/list failed while loading the plugins menu")?;
    hide_cli_only_plugin_marketplaces(&mut response);
    Ok(response)
}

pub(super) async fn fetch_additional_plugin_remote_sections(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
    plugin_sharing_enabled: bool,
    remote_plugin_enabled: bool,
) -> (Vec<PluginMarketplaceEntry>, Vec<PluginRemoteSectionError>) {
    let mut marketplaces = Vec::new();
    let mut section_errors = Vec::new();
    let mut sections = Vec::new();
    if !remote_plugin_enabled {
        sections.push((
            "vertical",
            "OpenAI Curated",
            vec![PluginListMarketplaceKind::Vertical],
        ));
    }
    sections.push((
        "workspace",
        "Workspace",
        vec![PluginListMarketplaceKind::WorkspaceDirectory],
    ));
    if plugin_sharing_enabled {
        sections.push((
            "shared-with-me",
            "Shared with me",
            vec![PluginListMarketplaceKind::SharedWithMe],
        ));
    } else {
        section_errors.push(plugin_sharing_disabled_remote_section_error());
    }

    for (section_id, label, marketplace_kinds) in sections {
        match request_plugin_list_for_kinds(request_handle.clone(), cwd.clone(), marketplace_kinds)
            .await
        {
            Ok(mut response) => {
                hide_cli_only_plugin_marketplaces(&mut response);
                marketplaces.extend(response.marketplaces);
            }
            Err(err) => {
                let message = format!("{err:#}");
                section_errors.push(PluginRemoteSectionError {
                    section_id: section_id.to_string(),
                    label: label.to_string(),
                    message: plugin_remote_section_error_message(label, &message),
                });
            }
        }
    }

    (marketplaces, section_errors)
}

fn plugin_remote_section_error_message(label: &str, err: &str) -> String {
    let next_step = plugin_remote_section_error_next_step(label, err);
    if next_step.is_empty() {
        err.to_string()
    } else {
        format!("{err} {next_step}")
    }
}

fn plugin_remote_section_error_next_step(label: &str, err: &str) -> &'static str {
    let err = err.to_ascii_lowercase();
    if err.contains("api key auth is not supported") {
        "Sign in with ChatGPT auth; API key auth cannot load remote plugin catalogs"
    } else if err.contains("authentication required")
        || err.contains("not signed in")
        || err.contains("not logged in")
    {
        "Sign in to ChatGPT, then try loading this section again"
    } else if err.contains("codex plugins are disabled")
        || err.contains("plugin sharing is disabled")
        || err.contains("plugin sharing is not enabled")
        || err.contains("feature disabled")
    {
        "Ask a workspace admin to enable Codex plugins or plugin sharing"
    } else if err.contains("workspace") && (err.contains("access") || err.contains("mismatch")) {
        "Switch to the matching workspace or ask the sharer for access"
    } else if err.contains("not found") || err.contains("status 404") {
        "Check that you are signed in to the correct workspace and still have access"
    } else if err.contains("old build") || err.contains("update codex") || err.contains("stale") {
        "Update Codex, then try opening the shared plugin again"
    } else if err.contains("service unavailable")
        || err.contains("temporarily unavailable")
        || err.contains("status 503")
        || err.contains("failed to send")
        || err.contains("request")
        || err.contains("status")
    {
        "Try again later; local plugin functionality is still available"
    } else if err.contains("disabled by admin") || err.contains("admin disabled") {
        "Ask a workspace admin to confirm plugin access"
    } else if label == "Shared with me" && err.contains("plugin") && err.contains("disabled") {
        "Ask the sharer or a workspace admin to confirm plugin access"
    } else {
        ""
    }
}

fn plugin_sharing_disabled_remote_section_error() -> PluginRemoteSectionError {
    PluginRemoteSectionError {
        section_id: "shared-with-me".to_string(),
        label: "Shared with me".to_string(),
        message: "Enable plugin sharing for this Codex session to load shared plugins".to_string(),
    }
}

const CLI_HIDDEN_PLUGIN_MARKETPLACES: &[&str] = &["openai-bundled"];

pub(super) fn hide_cli_only_plugin_marketplaces(response: &mut PluginListResponse) {
    response
        .marketplaces
        .retain(|marketplace| !CLI_HIDDEN_PLUGIN_MARKETPLACES.contains(&marketplace.name.as_str()));
}

pub(super) async fn request_plugin_list(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
) -> Result<PluginListResponse> {
    request_plugin_list_with_marketplace_kinds(request_handle, cwd, /*marketplace_kinds*/ None)
        .await
}

pub(super) async fn request_plugin_list_for_kinds(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
    marketplace_kinds: Vec<PluginListMarketplaceKind>,
) -> Result<PluginListResponse> {
    request_plugin_list_with_marketplace_kinds(request_handle, cwd, Some(marketplace_kinds)).await
}

async fn request_plugin_list_with_marketplace_kinds(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
    marketplace_kinds: Option<Vec<PluginListMarketplaceKind>>,
) -> Result<PluginListResponse> {
    let cwd = AbsolutePathBuf::try_from(cwd).wrap_err("plugin list cwd must be absolute")?;
    let request_id = RequestId::String(format!("plugin-list-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::PluginList {
            request_id,
            params: PluginListParams {
                cwds: Some(vec![cwd]),
                marketplace_kinds,
                force_refetch: false,
            },
        })
        .await
        .wrap_err("plugin/list failed in TUI")
}

pub(super) async fn fetch_plugin_detail(
    request_handle: AppServerRequestHandle,
    params: PluginReadParams,
) -> Result<PluginReadResponse> {
    let request_id = RequestId::String(format!("plugin-read-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::PluginRead { request_id, params })
        .await
        .wrap_err("plugin/read failed in TUI")
}

pub(super) async fn fetch_marketplace_add(
    request_handle: AppServerRequestHandle,
    cwd: PathBuf,
    source: String,
) -> Result<MarketplaceAddResponse> {
    let cwd = AbsolutePathBuf::try_from(cwd).wrap_err("marketplace/add cwd must be absolute")?;
    let source = marketplace_add_source_for_request(cwd.as_path(), source);
    let request_id = RequestId::String(format!("marketplace-add-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::MarketplaceAdd {
            request_id,
            params: MarketplaceAddParams {
                source,
                ref_name: None,
                sparse_paths: None,
            },
        })
        .await
        .wrap_err("marketplace/add failed in TUI")
}

fn marketplace_add_source_for_request(cwd: &std::path::Path, source: String) -> String {
    let (base_source, suffix) = if let Some((base, ref_name)) = source.rsplit_once('#') {
        (base, Some(format!("#{ref_name}")))
    } else if let Some((base, ref_name)) = source.rsplit_once('@') {
        (base, Some(format!("@{ref_name}")))
    } else {
        (source.as_str(), None)
    };

    if matches!(base_source, "." | "..")
        || base_source.starts_with("./")
        || base_source.starts_with("../")
        || base_source.starts_with(".\\")
        || base_source.starts_with("..\\")
    {
        let mut resolved = AbsolutePathBuf::resolve_path_against_base(base_source, cwd)
            .to_string_lossy()
            .into_owned();
        if let Some(suffix) = suffix {
            resolved.push_str(&suffix);
        }
        return resolved;
    }

    source
}

pub(super) async fn fetch_marketplace_remove(
    request_handle: AppServerRequestHandle,
    marketplace_name: String,
) -> Result<MarketplaceRemoveResponse> {
    let request_id = RequestId::String(format!("marketplace-remove-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::MarketplaceRemove {
            request_id,
            params: MarketplaceRemoveParams { marketplace_name },
        })
        .await
        .wrap_err("marketplace/remove failed in TUI")
}

pub(super) async fn fetch_marketplace_upgrade(
    request_handle: AppServerRequestHandle,
    marketplace_name: Option<String>,
) -> Result<MarketplaceUpgradeResponse> {
    let request_id = RequestId::String(format!("marketplace-upgrade-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::MarketplaceUpgrade {
            request_id,
            params: MarketplaceUpgradeParams { marketplace_name },
        })
        .await
        .wrap_err("marketplace/upgrade failed in TUI")
}
pub(super) async fn fetch_plugin_install(
    request_handle: AppServerRequestHandle,
    location: PluginLocation,
    plugin_name: String,
) -> Result<PluginInstallResponse> {
    let request_id = RequestId::String(format!("plugin-install-{}", Uuid::new_v4()));
    let (marketplace_path, remote_marketplace_name) = location.into_request_params();
    request_handle
        .request_typed(ClientRequest::PluginInstall {
            request_id,
            params: PluginInstallParams {
                marketplace_path,
                remote_marketplace_name,
                install_attempt_id: None,
                plugin_name,
            },
        })
        .await
        .wrap_err("plugin/install failed in TUI")
}

pub(super) async fn fetch_plugin_uninstall(
    request_handle: AppServerRequestHandle,
    plugin_id: String,
) -> Result<PluginUninstallResponse> {
    let request_id = RequestId::String(format!("plugin-uninstall-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::PluginUninstall {
            request_id,
            params: PluginUninstallParams { plugin_id },
        })
        .await
        .wrap_err("plugin/uninstall failed in TUI")
}

pub(super) async fn write_plugin_enabled(
    request_handle: AppServerRequestHandle,
    plugin_id: String,
    enabled: bool,
) -> Result<ConfigWriteResponse> {
    let request_id = RequestId::String(format!("plugin-enable-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::ConfigValueWrite {
            request_id,
            params: ConfigValueWriteParams {
                key_path: format!("plugins.{plugin_id}"),
                value: serde_json::json!({ "enabled": enabled }),
                merge_strategy: MergeStrategy::Upsert,
                file_path: None,
                expected_version: None,
            },
        })
        .await
        .wrap_err("config/value/write failed while updating plugin enablement in TUI")
}

pub(super) async fn write_hook_enabled(
    request_handle: AppServerRequestHandle,
    key: String,
    enabled: bool,
) -> Result<ConfigWriteResponse> {
    let request_id = RequestId::String(format!("hooks-config-write-{}", Uuid::new_v4()));
    request_handle
        .request_typed(ClientRequest::ConfigBatchWrite {
            request_id,
            params: ConfigBatchWriteParams {
                edits: vec![codex_app_server_protocol::ConfigEdit {
                    key_path: "hooks.state".to_string(),
                    value: serde_json::json!({
                        key: {
                            "enabled": enabled,
                        }
                    }),
                    merge_strategy: MergeStrategy::Upsert,
                }],
                file_path: None,
                expected_version: None,
                reload_user_config: true,
            },
        })
        .await
        .wrap_err("config/batchWrite failed while updating hook enablement in TUI")
}

pub(super) fn build_feedback_params(
    origin_thread_id: Option<ThreadId>,
    rollout_path: Option<PathBuf>,
    category: FeedbackCategory,
    reason: Option<String>,
    turn_id: Option<String>,
    consent: FeedbackConsent,
    destination: &FeedbackDestination,
) -> FeedbackParams {
    // The app-server `feedback/save` RPC handler selects persisted transcripts by thread ID.
    // The TUI can already know a future rollout path before the first turn writes it.
    let session_logs = consent == FeedbackConsent::SessionLogs;
    let extra_log_files = if session_logs && matches!(destination, FeedbackDestination::OpenAi(_)) {
        rollout_path.map(|rollout_path| vec![rollout_path])
    } else {
        None
    };
    let tag = match consent {
        FeedbackConsent::CloudHistory(_) => Some(("internal_safety_share_consent", "v1".into())),
        FeedbackConsent::NoteOnly | FeedbackConsent::SessionLogs => {
            turn_id.map(|id| ("turn_id", id))
        }
    };
    let tags = tag.map(|(key, value)| BTreeMap::from([(key.to_string(), value)]));
    FeedbackParams {
        classification: crate::bottom_pane::feedback_classification(category).to_string(),
        reason,
        thread_id: origin_thread_id.map(|thread_id| thread_id.to_string()),
        include_logs: consent != FeedbackConsent::NoteOnly,
        extra_log_files,
        tags,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_support::make_test_app;
    use app_test_support::ChatGptAuthFixture;
    use app_test_support::write_chatgpt_auth;
    use codex_app_server_protocol::PluginMarketplaceEntry;
    use codex_app_server_protocol::ThreadUsage;
    use codex_config::types::AuthCredentialsStoreMode;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn fetch_thread_usage_uses_app_server_auth_after_persisted_account_changes() {
        let mut app = make_test_app().await;
        let server = wiremock::MockServer::start().await;
        let thread_id = ThreadId::new();
        app.config.chatgpt_base_url = server.uri();
        app.cli_kv_overrides = vec![(
            "chatgpt_base_url".to_string(),
            toml::Value::String(server.uri()),
        )];
        app.config.cli_auth_credentials_store_mode = AuthCredentialsStoreMode::File;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/api/codex/config/bundle"))
            .respond_with(wiremock::ResponseTemplate::new(/*s*/ 200).set_body_string("{}"))
            .mount(&server)
            .await;
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            format!("chatgpt_base_url = {:?}\n", server.uri()),
        )
        .expect("persist endpoint for account config reloads");
        write_chatgpt_auth(
            app.config.codex_home.as_path(),
            ChatGptAuthFixture::new("chatgpt-token").account_id("account-123"),
            AuthCredentialsStoreMode::File,
        )
        .expect("write ChatGPT authentication");
        let app_server = crate::start_app_server_for_picker(
            crate::backend_id::BackendId::new(),
            &app.config,
            &crate::AppServerTarget::Embedded,
            app.cli_kv_overrides.clone(),
            app.loader_overrides.clone(),
            app.environment_manager.clone(),
        )
        .await
        .expect("start authenticated embedded app server");
        write_chatgpt_auth(
            app.config.codex_home.as_path(),
            ChatGptAuthFixture::new("different-token").account_id("different-account"),
            AuthCredentialsStoreMode::File,
        )
        .expect("replace persisted ChatGPT authentication");

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/api/codex/usage/thread_usage/query",
            ))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer chatgpt-token",
            ))
            .and(wiremock::matchers::header(
                "chatgpt-account-id",
                "account-123",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "thread_ids": [thread_id.to_string()]
            })))
            .respond_with(wiremock::ResponseTemplate::new(/*s*/ 200).set_body_json(
                serde_json::json!({
                    "threads": [{
                        "thread_id": thread_id.to_string(),
                        "estimated_usage_credits_micros": 0,
                        "estimated_usage_usd_micros": 0,
                        "native_usage_usd_micros": 750_000
                    }]
                }),
            ))
            .expect(/*r*/ 1)
            .mount(&server)
            .await;

        assert_eq!(
            fetch_thread_usage(app_server.request_handle(), thread_id)
                .await
                .expect("read thread usage through the authenticated app server"),
            ThreadUsageOutcome::Available(ThreadUsage {
                native_usage_usd_micros: Some(750_000),
                thread_id: thread_id.to_string(),
                estimated_usage_credits_micros: 0,
                estimated_usage_usd_micros: Some(0),
                groups: Vec::new(),
            })
        );
    }

    fn test_absolute_path(path: &str) -> AbsolutePathBuf {
        AbsolutePathBuf::try_from(PathBuf::from(path)).expect("absolute test path")
    }

    #[test]
    fn marketplace_add_source_for_request_resolves_relative_local_paths() {
        let cwd = if cfg!(windows) {
            PathBuf::from(r"C:\workspace\project")
        } else {
            PathBuf::from("/workspace/project")
        };

        let resolved = marketplace_add_source_for_request(&cwd, "./marketplace".to_string());
        assert!(std::path::Path::new(&resolved).is_absolute());
        assert_eq!(resolved, cwd.join("marketplace").display().to_string());
        assert_eq!(
            marketplace_add_source_for_request(&cwd, "./marketplace#main".to_string()),
            format!("{}#main", cwd.join("marketplace").display())
        );
        assert_eq!(
            marketplace_add_source_for_request(&cwd, "owner/repo".to_string()),
            "owner/repo"
        );
        assert_eq!(
            marketplace_add_source_for_request(&cwd, "~/marketplace".to_string()),
            "~/marketplace"
        );
    }

    #[test]
    fn hide_cli_only_plugin_marketplaces_removes_openai_bundled() {
        let mut response = PluginListResponse {
            marketplaces: vec![
                PluginMarketplaceEntry {
                    name: "openai-bundled".to_string(),
                    path: Some(test_absolute_path("/marketplaces/openai-bundled")),
                    interface: None,
                    plugins: Vec::new(),
                },
                PluginMarketplaceEntry {
                    name: "openai-curated".to_string(),
                    path: Some(test_absolute_path("/marketplaces/openai-curated")),
                    interface: None,
                    plugins: Vec::new(),
                },
            ],
            marketplace_load_errors: Vec::new(),
            featured_plugin_ids: Vec::new(),
        };

        hide_cli_only_plugin_marketplaces(&mut response);

        assert_eq!(
            response.marketplaces,
            vec![PluginMarketplaceEntry {
                name: "openai-curated".to_string(),
                path: Some(test_absolute_path("/marketplaces/openai-curated")),
                interface: None,
                plugins: Vec::new(),
            }]
        );
    }

    #[test]
    fn plugin_location_request_params_select_exactly_one_location() {
        let local_path = test_absolute_path("/marketplaces/local");

        assert_eq!(
            PluginLocation::Local {
                marketplace_path: local_path.clone()
            }
            .into_request_params(),
            (Some(local_path), None)
        );
        assert_eq!(
            PluginLocation::Remote {
                marketplace_name: "workspace-directory".to_string()
            }
            .into_request_params(),
            (None, Some("workspace-directory".to_string()))
        );
    }

    #[test]
    fn plugin_remote_section_error_message_adds_concrete_next_steps() {
        let cases = [
            (
                "Workspace",
                "chatgpt authentication required for remote plugin catalog",
                "Sign in to ChatGPT, then try loading this section again",
            ),
            (
                "OpenAI Curated",
                "chatgpt authentication required for remote plugin catalog; api key auth is not supported",
                "Sign in with ChatGPT auth; API key auth cannot load remote plugin catalogs",
            ),
            (
                "Shared with me",
                "remote plugin catalog request failed with status 404: missing",
                "Check that you are signed in to the correct workspace and still have access",
            ),
            (
                "Shared with me",
                "workspace access mismatch",
                "Switch to the matching workspace or ask the sharer for access",
            ),
            (
                "Shared with me",
                "old build fallback",
                "Update Codex, then try opening the shared plugin again",
            ),
            (
                "Shared with me",
                "remote service unavailable",
                "Try again later; local plugin functionality is still available",
            ),
            (
                "Workspace",
                "plugin disabled by admin",
                "Ask a workspace admin to confirm plugin access",
            ),
            (
                "Shared with me",
                "plugin sharing is not enabled",
                "Ask a workspace admin to enable Codex plugins or plugin sharing",
            ),
        ];

        for (label, err, next_step) in cases {
            assert_eq!(
                plugin_remote_section_error_message(label, err),
                format!("{err} {next_step}")
            );
        }
    }

    #[test]
    fn plugin_sharing_disabled_remote_section_error_targets_shared_with_me() {
        assert_eq!(
            plugin_sharing_disabled_remote_section_error(),
            PluginRemoteSectionError {
                section_id: "shared-with-me".to_string(),
                label: "Shared with me".to_string(),
                message: "Enable plugin sharing for this Codex session to load shared plugins"
                    .to_string(),
            }
        );
    }

    #[tokio::test]
    async fn mcp_inventory_omits_thread_id_for_closed_agent_thread() {
        let mut app = make_test_app().await;
        let thread_id = ThreadId::new();
        app.bind_thread_view(Some(thread_id));
        app.agents_mut().upsert(
            thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
            /*is_closed*/ false,
        );

        assert_eq!(
            app.mcp_inventory_request_thread_id(Some(thread_id)),
            Some(thread_id)
        );

        app.agents_mut().mark_closed(thread_id);

        assert_eq!(app.mcp_inventory_request_thread_id(Some(thread_id)), None);
    }

    #[test]
    fn build_feedback_params_includes_thread_id_and_rollout_path() {
        let thread_id = ThreadId::new();
        let rollout_path = PathBuf::from("/tmp/rollout.jsonl");

        let params = build_feedback_params(
            Some(thread_id),
            Some(rollout_path.clone()),
            FeedbackCategory::SafetyCheck,
            Some("needs follow-up".to_string()),
            Some("turn-123".to_string()),
            FeedbackConsent::SessionLogs,
            &FeedbackDestination::OpenAi(None),
        );

        assert_eq!(params.classification, "safety_check");
        assert_eq!(params.reason, Some("needs follow-up".to_string()));
        assert_eq!(params.thread_id, Some(thread_id.to_string()));
        assert_eq!(
            params
                .tags
                .as_ref()
                .and_then(|tags| tags.get("turn_id"))
                .map(String::as_str),
            Some("turn-123")
        );
        assert_eq!(params.include_logs, true);
        assert_eq!(params.extra_log_files, Some(vec![rollout_path]));
    }

    #[test]
    fn build_feedback_params_omits_rollout_path_without_logs() {
        let params = build_feedback_params(
            /*origin_thread_id*/ None,
            Some(PathBuf::from("/tmp/rollout.jsonl")),
            FeedbackCategory::GoodResult,
            /*reason*/ None,
            /*turn_id*/ None,
            FeedbackConsent::NoteOnly,
            &FeedbackDestination::OpenAi(None),
        );

        assert_eq!(params.classification, "good_result");
        assert_eq!(params.reason, None);
        assert_eq!(params.thread_id, None);
        assert_eq!(params.tags, None);
        assert_eq!(params.include_logs, false);
        assert_eq!(params.extra_log_files, None);
    }
}
