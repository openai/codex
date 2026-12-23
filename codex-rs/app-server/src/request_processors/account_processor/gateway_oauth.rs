//! Gateway sign-in RPCs share credentials with inference and bind cancellation to the initiating connection.
//! Cancellation is acknowledged only after the active login releases its slot.

use super::*;
use crate::gateway_oauth_notifications::provider_status;
use crate::gateway_oauth_notifications::status_fields;
use crate::transport::ConnectionId;
use codex_app_server_protocol::GatewayOAuthCancelResponse;
use codex_app_server_protocol::GatewayOAuthLoginResponse;
use codex_app_server_protocol::GatewayOAuthReadResponse;
use codex_login::GatewayAuthStatus;
use codex_login::OAuthSessionManager;
use codex_model_provider::GatewayAuthManager;
use std::collections::hash_map::Entry;
use std::sync::PoisonError;

pub(super) struct ActiveGatewayLogin {
    owner: ConnectionId,
    cancel: CancellationToken,
    finished: CancellationToken,
}

impl ActiveGatewayLogin {
    fn cancel(&self) -> CancellationToken {
        self.cancel.cancel();
        self.finished.clone()
    }
}

struct LoginGuard(Arc<std::sync::Mutex<Option<ActiveGatewayLogin>>>);

impl Drop for LoginGuard {
    fn drop(&mut self) {
        if let Some(active) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            active.finished.cancel();
        }
    }
}

async fn pending_sign_ins(
    sessions: &[Arc<OAuthSessionManager>],
    cancel: &CancellationToken,
) -> Result<Vec<Arc<OAuthSessionManager>>, JSONRPCErrorError> {
    let mut pending = Vec::new();
    for session in sessions {
        let needs_login = tokio::select! {
            result = session.needs_login() => result.map_err(|_| internal_error("Could not check saved Gateway sign-in"))?,
            _ = cancel.cancelled() => return Err(invalid_request("Gateway sign-in cancelled")),
        };
        if needs_login {
            pending.push(Arc::clone(session));
        }
    }
    Ok(pending)
}

async fn browser_sign_ins(
    sessions: &[Arc<OAuthSessionManager>],
    cancel: &CancellationToken,
) -> Result<Vec<Arc<OAuthSessionManager>>, JSONRPCErrorError> {
    // If all sign-ins are ready, an explicit login means reconnect to both.
    // Check saved credentials on startup before a refresh can hide an expired login.
    if sessions.len() > 1 && !all_signed_in(sessions) {
        for session in sessions {
            let status = tokio::select! {
                result = session.status() => result.map_err(|_| internal_error("Could not check saved Gateway sign-in"))?,
                _ = cancel.cancelled() => return Err(invalid_request("Gateway sign-in cancelled")),
            };
            if status != GatewayAuthStatus::Succeeded {
                return pending_sign_ins(sessions, cancel).await;
            }
        }
    }
    Ok(sessions.to_vec())
}

fn supports_device_code(session: &OAuthSessionManager) -> bool {
    session.config().device_authorization_url.is_some()
}

// Browser login sends each URL in a separate notification. The login RPC
// has room for only one device code in its response.
async fn pending_device_sign_in(
    sessions: &[Arc<OAuthSessionManager>],
    cancel: &CancellationToken,
) -> Result<Option<Arc<OAuthSessionManager>>, JSONRPCErrorError> {
    let unsupported = || invalid_request("The gateway does not support device authorization");
    if !sessions.iter().any(|session| supports_device_code(session)) {
        return Err(unsupported());
    }
    let pending = pending_sign_ins(sessions, cancel).await?;
    match pending.as_slice() {
        [] => Ok(None),
        [session] if supports_device_code(session) => Ok(Some(Arc::clone(session))),
        [_] => Err(unsupported()),
        _ => Err(invalid_request(
            "Use browser sign-in to authorize multiple gateway credentials",
        )),
    }
}

fn all_signed_in(sessions: &[Arc<OAuthSessionManager>]) -> bool {
    provider_status(sessions.iter().map(|session| session.snapshot_status()))
        == Some(GatewayAuthStatus::Succeeded)
}

// Earlier credentials can expire while the user approves a later sign-in.
fn finish_login(
    sessions: &[Arc<OAuthSessionManager>],
) -> std::io::Result<GatewayOAuthLoginResponse> {
    if sessions.len() > 1 && !all_signed_in(sessions) {
        return Err(std::io::Error::other(
            "Another gateway sign-in is required. Sign in again.",
        ));
    }
    Ok(GatewayOAuthLoginResponse { prompt: None })
}

impl AccountRequestProcessor {
    async fn gateway_client(
        &self,
        model_provider: Option<String>,
    ) -> Result<(Arc<Config>, Option<Arc<GatewayAuthManager>>), JSONRPCErrorError> {
        let config = config_for_provider(&self.config_manager, model_provider.as_deref()).await?;
        if model_provider.is_some() {
            self.config_manager
                .check_thread_model_provider(&config)
                .await
                .map_err(|err| config_load_error(&err))?;
        }
        let manager = codex_model_provider::create_model_provider(
            config.model_provider.clone(),
            Some(Arc::clone(&self.auth_manager)),
        )
        .gateway_auth_manager()
        .map_err(|error| internal_error(error.to_string()))?;
        // Keep sign-in status alive when clients alternate between providers.
        if let Some(manager) = &manager {
            self.gateway_clients
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(config.model_provider_id.clone(), Arc::clone(manager));
        }
        Ok((config, manager))
    }

    pub(super) async fn logout_gateway(&self) -> Result<(), JSONRPCErrorError> {
        // Resolve the current provider exactly as sign-in does. Never delete a grant
        // selected from stale startup configuration if the active config is unreadable.
        let manager = match self.gateway_client(/*model_provider*/ None).await {
            Ok((_, Some(manager))) => manager,
            Ok((_, None)) => return Ok(()),
            Err(error) => {
                // Regular account logout must still work with a broken config.
                if self.config.model_provider.gateway_oauth.is_none()
                    && self
                        .gateway_clients
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty()
                {
                    return Ok(());
                }
                return Err(error);
            }
        };
        // Reserve every login before deleting credentials. If another process is
        // signing in upstream, leave the gateway sign-in intact too.
        let failed = |err| internal_error(format!("gateway logout failed: {err}"));
        let mut reservations = HashMap::new();
        for session in manager.oauth_sessions() {
            // Different credential stores can share the same login lock.
            if let Entry::Vacant(slot) = reservations.entry(session.credential_id()) {
                slot.insert(session.try_start_login().map_err(failed)?);
            }
        }
        for session in manager.oauth_sessions() {
            session.logout().await.map_err(failed)?;
        }
        Ok(())
    }

    pub(crate) async fn gateway_oauth_read(
        &self,
        params: codex_app_server_protocol::GatewayOAuthReadParams,
    ) -> Result<GatewayOAuthReadResponse, JSONRPCErrorError> {
        let (config, manager) = self.gateway_client(params.model_provider).await?;
        let sessions: Vec<_> = manager
            .iter()
            .flat_map(|manager| manager.oauth_sessions())
            .collect();
        let mut statuses = Vec::with_capacity(sessions.len());
        let mut pending = Vec::new();
        for session in &sessions {
            let status = session
                .status()
                .await
                .map_err(|err| internal_error(err.to_string()))?;
            if status != GatewayAuthStatus::Succeeded {
                pending.push(session);
            }
            statuses.push(status);
        }
        // For a single sign-in, keep reporting device support even after login.
        let supports_device_auth = match (sessions.as_slice(), pending.as_slice()) {
            ([session], _) => supports_device_code(session),
            (_, [session]) => supports_device_code(session),
            _ => false,
        };
        let state = provider_status(statuses).map(status_fields);
        Ok(GatewayOAuthReadResponse {
            provider_id: config.model_provider_id.clone(),
            provider_name: config.model_provider.name.clone(),
            required: state.is_some(),
            supports_device_auth,
            status: state.as_ref().map(|state| state.0),
            error: state.and_then(|state| state.1),
        })
    }

    pub(crate) async fn gateway_oauth_login(
        &self,
        params: codex_app_server_protocol::GatewayOAuthLoginParams,
        owner: ConnectionId,
        connection_gate: &crate::connection_rpc_gate::ConnectionRpcGate,
    ) -> Result<GatewayOAuthLoginResponse, JSONRPCErrorError> {
        if params.target.is_some() {
            return Err(invalid_request(
                "Explicit gateway OAuth targets are available only during startup",
            ));
        }
        let cancel = CancellationToken::new();
        let guard = {
            let mut active = self
                .gateway_login
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if connection_gate.is_closed() {
                return Err(invalid_request("The connection is closed"));
            }
            if active.is_some() {
                return Err(invalid_request("Gateway sign-in is already in progress"));
            }
            *active = Some(ActiveGatewayLogin {
                owner,
                cancel: cancel.clone(),
                finished: CancellationToken::new(),
            });
            LoginGuard(Arc::clone(&self.gateway_login))
        };
        let (config, manager) = self.gateway_client(params.model_provider).await?;
        let sessions: Vec<_> = manager
            .iter()
            .flat_map(|manager| manager.oauth_sessions())
            .cloned()
            .collect();
        if sessions.is_empty() {
            return Err(invalid_request(
                "The selected provider does not use gateway OAuth",
            ));
        }
        if config.model_provider.requires_openai_auth
            && config.model_provider.env_key.is_none()
            && config.model_provider.experimental_bearer_token.is_none()
            && config.model_provider.auth.is_none()
            && self.auth_manager.auth_cached().is_none()
        {
            return Err(invalid_request(
                "Sign in to your primary account before signing in to the gateway",
            ));
        }

        if params.device_auth {
            return self
                .prompt_with_device_code(
                    sessions,
                    config.model_provider_id.clone(),
                    owner,
                    cancel,
                    guard,
                )
                .await;
        }

        for session in browser_sign_ins(&sessions, &cancel).await? {
            self.prompt_in_browser(&session, &config.model_provider_id, owner, &cancel)
                .await?;
        }
        finish_login(&sessions).map_err(|err| internal_error(err.to_string()))
    }

    async fn prompt_with_device_code(
        &self,
        sessions: Vec<Arc<OAuthSessionManager>>,
        provider_id: String,
        owner: ConnectionId,
        cancel: CancellationToken,
        guard: LoginGuard,
    ) -> Result<GatewayOAuthLoginResponse, JSONRPCErrorError> {
        let Some(session) = pending_device_sign_in(&sessions, &cancel).await? else {
            return finish_login(&sessions).map_err(|err| internal_error(err.to_string()));
        };

        // Reply with the code so the user can enter it. Send the result
        // later through `account/gatewayOAuth/changed`.
        let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel();
        let login_id = uuid::Uuid::new_v4().to_string();
        let outgoing = Arc::clone(&self.outgoing);
        let login = tokio::spawn(async move {
            let result = session
                .login_with_device_code(cancel.cancelled(), |prompt| {
                    let _ = prompt_tx.send(codex_app_server_protocol::GatewayOAuthPrompt {
                        login_id: login_id.clone(),
                        verification_url: prompt.verification_uri.to_string(),
                        user_code: prompt.user_code.clone(),
                    });
                })
                .await
                .and_then(|()| finish_login(&sessions));
            drop(guard);
            let status = if result.is_ok() {
                codex_app_server_protocol::GatewayOAuthStatus::Succeeded
            } else {
                codex_app_server_protocol::GatewayOAuthStatus::Failed
            };
            outgoing
                .send_server_notification_to_connections(
                    &[owner],
                    ServerNotification::GatewayOAuthChanged(
                        codex_app_server_protocol::GatewayOAuthChangedNotification {
                            login_id: Some(login_id),
                            auth_url: None,
                            provider_id,
                            status,
                            error: result.as_ref().err().map(ToString::to_string),
                        },
                    ),
                )
                .await;
            result
        });
        match prompt_rx.await {
            Ok(prompt) => Ok(GatewayOAuthLoginResponse {
                prompt: Some(prompt),
            }),
            Err(_) => login
                .await
                .map_err(|err| internal_error(err.to_string()))?
                .map_err(|err| internal_error(err.to_string())),
        }
    }

    async fn prompt_in_browser(
        &self,
        session: &OAuthSessionManager,
        provider_id: &str,
        owner: ConnectionId,
        cancel: &CancellationToken,
    ) -> Result<(), JSONRPCErrorError> {
        let (url_tx, url_rx) = tokio::sync::oneshot::channel();
        let login = session.login_with_browser(cancel.cancelled(), |url| {
            let _ = url_tx.send(url.to_string());
        });
        tokio::pin!(login);
        let result = tokio::select! {
            result = &mut login => result,
            url = url_rx => {
                if let Ok(url) = url {
                    let notification = codex_app_server_protocol::GatewayOAuthChangedNotification {
                        login_id: None,
                        auth_url: Some(url),
                        provider_id: provider_id.to_owned(),
                        status: codex_app_server_protocol::GatewayOAuthStatus::Started,
                        error: None,
                    };
                    self.outgoing.send_server_notification_to_connections(
                        &[owner], ServerNotification::GatewayOAuthChanged(notification),
                    ).await;
                }
                login.await
            }
        };
        result.map_err(|err| internal_error(err.to_string()))
    }

    pub(crate) async fn gateway_oauth_cancel(
        &self,
        owner: ConnectionId,
    ) -> Result<GatewayOAuthCancelResponse, JSONRPCErrorError> {
        let finished = {
            let active = self
                .gateway_login
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(active) = active.as_ref() else {
                return Ok(GatewayOAuthCancelResponse {});
            };
            if active.owner != owner {
                return Err(invalid_request(
                    "Gateway sign-in belongs to another connection",
                ));
            }
            active.cancel()
        };
        finished.cancelled().await;
        Ok(GatewayOAuthCancelResponse {})
    }

    pub(crate) fn gateway_connection_closed(&self, owner: ConnectionId) {
        let active = self
            .gateway_login
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = active.as_ref()
            && active.owner == owner
        {
            active.cancel.cancel();
        }
    }

    pub(super) async fn cancel_gateway_login(&self) {
        let finished = {
            let active = self
                .gateway_login
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(active) = active.as_ref() else {
                return;
            };
            active.cancel()
        };
        finished.cancelled().await;
    }
}
