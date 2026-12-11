//! Managed account-session lifecycle. Only display metadata crosses the protocol boundary.

use super::account_switching_policy::check_account_switch_policy;
use super::account_switching_policy::selected_commercial_workspace;
use super::*;
use codex_app_server_protocol::AccountSession;
use codex_app_server_protocol::AccountSessionWorkspace;
use codex_app_server_protocol::AccountSessionWorkspaceKind;
use codex_app_server_protocol::AccountSessionsAddParams;
use codex_app_server_protocol::AccountSessionsAddResponse;
use codex_app_server_protocol::AccountSessionsListParams;
use codex_app_server_protocol::AccountSessionsResponse;
use codex_app_server_protocol::AccountSessionsSwitchParams;
use codex_app_server_protocol::AccountSessionsSwitchResponse;
use codex_core::McpRefreshReason;
use codex_login::SavedAccount;
use codex_login::SavedWorkspace;
use futures::future::BoxFuture;

impl AccountRequestProcessor {
    pub(crate) async fn list_account_sessions(
        &self,
        params: AccountSessionsListParams,
    ) -> Result<AccountSessionsResponse, JSONRPCErrorError> {
        if params.refresh_workspace_metadata && self.active_login.lock().await.is_some() {
            return Err(invalid_request(
                "Finish or cancel the current login before refreshing workspaces",
            ));
        }
        let saved = if self.auth_manager.supports_saved_accounts() {
            let mut saved = self
                .auth_manager
                .saved_accounts()
                .map_err(|error| invalid_request(error.to_string()))?;
            for account in &mut saved {
                if params.refresh_workspace_metadata && account.active {
                    let auth = self
                        .auth_manager
                        .auth()
                        .await
                        .ok_or_else(|| invalid_request("Authentication is unavailable"))?;
                    let layers = self.workspace_policy(&auth).await?;
                    match self.workspace_memberships(&auth, &layers).await {
                        Ok(memberships) => {
                            account.metadata.workspaces = saved_workspaces(memberships);
                            self.auth_manager
                                .cache_saved_workspaces(
                                    &account.id,
                                    account.workspace_id.as_deref(),
                                    account.metadata.workspaces.clone(),
                                )
                                .map_err(|err| invalid_request(err.to_string()))?;
                        }
                        Err(error) if account.metadata.workspaces.is_empty() => {
                            return Err(error.into());
                        }
                        Err(_) => {}
                    }
                }
            }
            saved
        } else {
            let auth = if params.refresh_workspace_metadata {
                self.auth_manager.auth().await
            } else {
                self.auth_manager.auth_cached()
            }
            .filter(|_| !self.auth_manager.has_external_auth());
            let mut saved = Vec::new();
            if let Some(auth) = auth
                && let Some(mut account) = SavedAccount::active(&auth)
            {
                if params.refresh_workspace_metadata {
                    let layers = self.workspace_policy(&auth).await?;
                    account.metadata.workspaces =
                        saved_workspaces(self.workspace_memberships(&auth, &layers).await?);
                }
                saved.push(account);
            }
            saved
        };
        if let Some(active) = saved.first() {
            self.ensure_active_session(&active.id, active.workspace_id.as_deref())?;
        }
        Ok(self.sessions_response(saved))
    }

    fn ensure_active_session(
        &self,
        session_id: &str,
        workspace_id: Option<&str>,
    ) -> Result<(), JSONRPCErrorError> {
        let current = self.auth_manager.auth_cached();
        if self.auth_manager.has_external_auth()
            || current
                .as_ref()
                .and_then(CodexAuth::managed_account_session_id)
                .as_deref()
                != Some(session_id)
            || current.and_then(|auth| auth.get_account_id()).as_deref() != workspace_id
        {
            return Err(invalid_request(
                "Authentication changed during workspace switching",
            ));
        }
        Ok(())
    }

    fn sessions_response(&self, mut saved: Vec<SavedAccount>) -> AccountSessionsResponse {
        if !self.auth_manager.supports_saved_accounts() {
            saved.truncate(1);
        }
        let active_session_id = saved.first().map(|account| account.id.clone());
        let mut sessions = Vec::with_capacity(saved.len());
        for account in saved {
            let mut workspaces = account.metadata.workspaces;
            if workspaces.is_empty()
                && let Some(workspace_id) = &account.workspace_id
            {
                workspaces.push(SavedWorkspace {
                    account_id: workspace_id.clone(),
                    ..Default::default()
                });
            }
            sessions.push(AccountSession {
                session_id: account.id,
                email: account.email,
                user_id: account.user_id,
                display_name: None,
                image_url: None,
                last_used_at: account.metadata.last_used_at.timestamp(),
                is_active: account.active,
                selected_workspace_account_id: account.workspace_id,
                workspaces: workspaces
                    .into_iter()
                    .map(|workspace| AccountSessionWorkspace {
                        account_id: workspace.account_id,
                        name: workspace.name,
                        image_url: workspace.image_url,
                        kind: match workspace.kind.as_deref() {
                            Some("personal") => Some(AccountSessionWorkspaceKind::Personal),
                            Some("workspace") => Some(AccountSessionWorkspaceKind::Workspace),
                            _ => None,
                        },
                        is_deactivated: workspace.is_deactivated,
                        is_fedramp_compliant_workspace: workspace.is_fedramp_compliant_workspace,
                        can_access_with_session: workspace.can_access_with_session,
                    })
                    .collect(),
            });
        }
        AccountSessionsResponse {
            supports_chatgpt_account_switching: false,
            active_session_id,
            sessions,
        }
    }

    // Keep the browser-login future off the shared RPC dispatcher stack.
    #[inline(never)]
    pub(crate) fn add_account_session<'a>(
        &'a self,
        params: AccountSessionsAddParams,
    ) -> BoxFuture<'a, Result<AccountSessionsAddResponse, JSONRPCErrorError>> {
        Box::pin(async move {
            if params.switch_to_added_account {
                return Err(invalid_request(
                    "Use accountSession/switch after adding an account",
                ));
            }
            if self.active_login.lock().await.is_some() {
                return Err(invalid_request(
                    "Finish or cancel the current sign-in before adding an account",
                ));
            }
            self.auth_manager
                .auth()
                .await
                .ok_or_else(|| invalid_request("Authentication is unavailable"))?;
            let login = self
                .auth_manager
                .add_account_login(std::sync::Arc::new(self.clone()))
                .await
                .map_err(|err| invalid_request(err.to_string()))?;
            self.authorize_cross_account_source(login.source_auth())
                .await?;
            let mut opts = self
                .login_chatgpt_common(
                    /*codex_streamlined_login*/ true,
                    LoginSuccessPage::default(),
                )
                .await?;
            opts.add_account_login = Some(login);
            let (login_id, auth_url) = self.start_browser_login(opts, /*pause*/ None).await?;
            Ok(AccountSessionsAddResponse { login_id, auth_url })
        })
    }

    async fn authorize_cross_account_source(
        &self,
        source: &CodexAuth,
    ) -> Result<(), JSONRPCErrorError> {
        if source.is_fedramp_account() {
            return Err(invalid_request(
                "Account switching is unavailable in government workspaces",
            ));
        }
        let layers = self.workspace_policy(source).await?;
        check_account_switch_policy(
            &self.workspace_memberships(source, &layers).await?,
            source.get_account_id().as_deref(),
        )?;
        Ok(())
    }

    async fn workspace_policy(
        &self,
        source: &CodexAuth,
    ) -> Result<codex_config::ConfigLayerStack, JSONRPCErrorError> {
        let layers = self
            .config_manager
            .load_config_layers(/*cwd*/ None)
            .await
            .map_err(|_| internal_error("Failed to load workspace policy"))?;
        if self.auth_manager.auth_change_state_for(source).is_none() {
            return Err(invalid_request(
                "Authentication changed while loading workspace policy",
            ));
        }
        Ok(layers)
    }

    async fn workspace_memberships(
        &self,
        auth: &CodexAuth,
        layers: &codex_config::ConfigLayerStack,
    ) -> Result<codex_backend_client::AccountsCheckResponse, MembershipError> {
        let client = BackendClient::from_auth(
            codex_cloud_config::account_check_base_url(layers, auth.is_fedramp_account()),
            auth,
            self.config.http_client_factory(),
        );
        tokio::time::timeout(
            Duration::from_secs(/*secs*/ 30),
            client.get_accounts_check(),
        )
        .await
        .map_err(|_| MembershipError::TimedOut)?
        .map_err(|error| {
            if error.is_unauthorized() {
                MembershipError::Expired
            } else {
                MembershipError::Unavailable
            }
        })
    }

    pub(crate) async fn switch_account_session(
        &self,
        params: AccountSessionsSwitchParams,
        threads: &crate::request_processors::ThreadRequestProcessor,
        admission: &crate::turn_admission::TurnAdmission,
    ) -> Result<AccountSessionsSwitchResponse, JSONRPCErrorError> {
        if self.active_login.lock().await.is_some() {
            return Err(invalid_request(
                "Finish or cancel the current login before switching workspaces",
            ));
        }
        self.auth_manager
            .validate_workspace_switch(&params.session_id, &params.account_id)
            .map_err(|error| invalid_request(error.to_string()))?;
        if self
            .auth_manager
            .auth_cached()
            .and_then(|auth| auth.get_account_id())
            .as_deref()
            == Some(&params.account_id)
        {
            return self.account_session_switch_response(&params).await;
        }
        let auth = self
            .auth_manager
            .auth_cached()
            .ok_or_else(|| invalid_request("Authentication is unavailable"))?;
        let layers = self.workspace_policy(&auth).await?;
        let memberships = self.workspace_memberships(&auth, &layers).await?;
        let target = selected_commercial_workspace(&memberships, Some(&params.account_id))?;
        // The exchange strips the FedRAMP hint from the server session's token templates.
        if auth.is_fedramp_account() {
            return Err(invalid_request("Sign in to switch government workspaces"));
        }
        self.auth_manager
            .validate_workspace_switch(&params.session_id, &params.account_id)
            .map_err(|error| invalid_request(error.to_string()))?;
        if target.can_access_with_session == Some(false) {
            if !params.allow_browser_login {
                return Err(invalid_request(
                    "The selected workspace requires a new sign-in",
                ));
            }
            let mut opts = self
                .login_chatgpt_common(
                    /*codex_streamlined_login*/ true,
                    LoginSuccessPage::default(),
                )
                .await?;
            opts.workspace_login = Some(
                auth.workspace_login(
                    &params.session_id,
                    params.account_id.clone(),
                    target.sso_connection_name.clone(),
                )
                .map_err(|error| invalid_request(error.to_string()))?,
            );
            opts.forced_chatgpt_workspace_id = Some(vec![params.account_id]);
            let pause = admission.pause().await?;
            threads.unload_for_workspace_switch().await?;
            let (login_id, auth_url) = self.start_browser_login(opts, Some(pause)).await?;
            return Ok(AccountSessionsSwitchResponse::BrowserLogin { login_id, auth_url });
        }
        let _pause = admission.pause().await?;
        threads.unload_for_workspace_switch().await?;
        let switched = self
            .auth_manager
            .switch_workspace(&params.session_id, &params.account_id)
            .await
            .map_err(|error| invalid_request(error.to_string()))?;
        let auth_changes = self.auth_manager.auth_change_state_receiver();
        let owner_generation = auth_changes.borrow().owner_generation;
        self.reload_workspace_config().await;
        // Routing includes fatal authorization and policy checks. Restore the
        // previous login on any failure, unless another auth operation replaced it.
        if let Err(error) = self.read_account(/*request*/ None).await {
            let rollback = self.auth_manager.rollback_workspace_switch(switched).await;
            self.reload_workspace_config().await;
            rollback.map_err(|rollback| internal_error(format!("Workspace validation failed: {error}; could not restore the previous workspace: {rollback}")))?;
            return Err(internal_error(format!(
                "Workspace validation failed: {error}"
            )));
        }
        self.thread_manager
            .invalidate_mcp_runtimes_for(McpRefreshReason::AccountWorkspaceSwitched)
            .await;
        self.model_catalog.invalidate().await;
        Self::maybe_refresh_plugin_caches_for_current_config(
            &self.config_manager,
            &self.thread_manager,
            self.auth_manager.auth_cached(),
        )
        .await;
        self.outgoing
            .send_account_notification(
                /*connection_id*/ None,
                &auth_changes,
                owner_generation,
                AccountNotification::Updated(self.current_account_updated_notification()),
            )
            .await;
        self.ensure_active_session(&params.session_id, Some(&params.account_id))?;
        Ok(AccountSessionsSwitchResponse::Switched {
            sessions: self.sessions_response(switched.accounts),
        })
    }

    async fn reload_workspace_config(&self) {
        self.config_manager
            .update_managed_config_loader(self.auth_manager.clone(), &self.config)
            .await;
        self.config_manager
            .sync_default_client_residency_requirement()
            .await;
    }

    async fn account_session_switch_response(
        &self,
        params: &AccountSessionsSwitchParams,
    ) -> Result<AccountSessionsSwitchResponse, JSONRPCErrorError> {
        let response = self
            .list_account_sessions(AccountSessionsListParams {
                refresh_workspace_metadata: false,
            })
            .await?;
        if response.active_session_id.as_deref() != Some(&params.session_id)
            || !response.sessions.iter().any(|session| {
                session.session_id == params.session_id
                    && session.selected_workspace_account_id.as_deref() == Some(&params.account_id)
            })
        {
            return Err(invalid_request(
                "Authentication changed during workspace switching",
            ));
        }
        Ok(AccountSessionsSwitchResponse::Switched { sessions: response })
    }
}

enum MembershipError {
    Expired,
    TimedOut,
    Unavailable,
}

impl From<MembershipError> for JSONRPCErrorError {
    fn from(value: MembershipError) -> Self {
        match value {
            MembershipError::Expired => invalid_request("This account needs to sign in again"),
            MembershipError::TimedOut => internal_error("Workspace metadata request timed out"),
            MembershipError::Unavailable => internal_error("Failed to fetch workspace metadata"),
        }
    }
}

fn saved_workspaces(
    memberships: codex_backend_client::AccountsCheckResponse,
) -> Vec<SavedWorkspace> {
    let mut accounts = memberships.accounts;
    accounts.sort_by_key(|account| {
        memberships
            .account_ordering
            .iter()
            .position(|id| id == &account.id)
            .unwrap_or(usize::MAX)
    });
    accounts
        .into_iter()
        .map(|account| SavedWorkspace {
            is_fedramp_compliant_workspace: account.is_government_workspace(),
            account_id: account.id,
            name: account.name,
            image_url: account.profile_picture_url,
            kind: Some(account.structure),
            is_deactivated: account.is_deactivated,
            can_access_with_session: account.can_access_with_session,
        })
        .collect()
}

impl codex_login::SavedAccountWorkspaceLoader for AccountRequestProcessor {
    fn load<'a>(
        &'a self,
        access_token: &'a str,
        workspace: &'a str,
    ) -> codex_login::ExternalAuthFuture<'a, Vec<SavedWorkspace>> {
        Box::pin(async move {
            let source = self
                .auth_manager
                .auth()
                .await
                .ok_or_else(|| std::io::Error::other("The source account changed"))?;
            let layers = self
                .workspace_policy(&source)
                .await
                .map_err(|error| std::io::Error::other(error.message))?;
            let source_memberships = self
                .workspace_memberships(&source, &layers)
                .await
                .map_err(|error| std::io::Error::other(JSONRPCErrorError::from(error).message))?;
            check_account_switch_policy(&source_memberships, source.get_account_id().as_deref())
                .map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.message)
                })?;
            let client = BackendClient::new_without_redirects(
                codex_cloud_config::account_check_base_url(&layers, /*fedramp*/ false),
                self.config.http_client_factory(),
            )
            .with_bearer_token(access_token.to_owned())
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Could not authenticate the new account",
                )
            })?
            .with_chatgpt_account_id(workspace);
            let memberships =
                tokio::time::timeout(Duration::from_secs(30), client.get_accounts_check())
                    .await
                    .map_err(|_| {
                        std::io::Error::other(
                            "Checking the new account’s workspace permissions timed out",
                        )
                    })?
                    .map_err(|_| {
                        std::io::Error::other(
                            "Could not check the new account’s workspace permissions",
                        )
                    })?;
            check_account_switch_policy(&memberships, Some(workspace)).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.message)
            })?;
            Ok(saved_workspaces(memberships))
        })
    }
}
